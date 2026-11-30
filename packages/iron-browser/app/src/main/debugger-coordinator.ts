import { MAX_BODY_BYTES } from '../shared/request-dedup-core';

export interface DebuggerLike {
  isAttached(): boolean;
  attach(protocolVersion?: string): void;
  detach(): void;
  sendCommand(
    method: string,
    commandParams?: Record<string, unknown>,
    sessionId?: string,
  ): Promise<unknown>;
  on(event: 'detach', listener: (event: unknown, reason: string) => void): unknown;
  on(
    event: 'message',
    listener: (event: unknown, method: string, params: unknown, sessionId?: string) => void,
  ): unknown;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  off?(event: 'detach' | 'message', listener: (...args: any[]) => void): unknown;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  removeListener?(event: 'detach' | 'message', listener: (...args: any[]) => void): unknown;
}

export const NETWORK_ENABLE_PARAMS_IDENTICAL_FOR_EVERY_PARTICIPANT_SINCE_LAST_CALL_WINS = Object.freeze({
  maxTotalBufferSize: 1,
  maxResourceBufferSize: 1,
  maxPostDataSize: MAX_BODY_BYTES,
});

export interface DebuggerTarget {
  readonly id: number;
  isDestroyed(): boolean;
  once(event: 'destroyed', listener: () => void): unknown;
  readonly debugger: DebuggerLike;
}

export interface CoordinatedDebuggerClient {
  isAttached(wc: DebuggerTarget | null | undefined): boolean;
  ensureAttached(wc: DebuggerTarget): Promise<boolean>;
  registerParticipant(wc: DebuggerTarget, id: string, hooks: DebuggerParticipantHooks): () => void;
  prepareChildSession?(wc: DebuggerTarget, child: ChildSessionInfo): Promise<ChildSessionVerdict>;
  sendCommand<R = unknown>(wc: DebuggerTarget, method: string, params?: Record<string, unknown>, sessionId?: string): Promise<R>;
}

export interface ChildSessionInfo {
  sessionId: string;
  targetType: string;
  targetId: string;
  url: string;
}

const SETTLED_FULFILLED = 'fulfilled';
const TARGET_ATTACHED = 'Target.attachedToTarget';
const TARGET_DETACHED = 'Target.detachedFromTarget';

export const CHILD_SESSION_VERDICT = { resume: 'resume', keepPaused: 'keepPaused' } as const;
export type ChildSessionVerdict = (typeof CHILD_SESSION_VERDICT)[keyof typeof CHILD_SESSION_VERDICT];

export interface DebuggerParticipantHooks {
  prepareChildSessionWithinOwnDeadline?: (child: ChildSessionInfo) => Promise<ChildSessionVerdict | void> | ChildSessionVerdict | void;
  onDetach?: (reason: string) => void;
  onReattach?: () => Promise<void> | void;
  onMessage?: (method: string, params: unknown) => void;
  onChildSessionMessage?: (method: string, params: unknown, sessionId: string) => void;
  onDestroyed?: () => void;
}

function notifyEachIsolatingFailures(
  participants: Iterable<DebuggerParticipantHooks>,
  notify: (participant: DebuggerParticipantHooks) => void,
): void {
  for (const participant of Array.from(participants)) {
    try {
      notify(participant);
    } catch {
      continue;
    }
  }
}

function trackChildSession(sessions: Map<string, string>, method: string, rawParams: unknown): void {
  const params = (rawParams ?? {}) as { sessionId?: unknown; targetInfo?: { targetId?: unknown }; targetId?: unknown };
  if (method === TARGET_ATTACHED && typeof params.sessionId === 'string' && typeof params.targetInfo?.targetId === 'string') {
    sessions.set(params.targetInfo.targetId, params.sessionId);
  } else if (method === TARGET_DETACHED && typeof params.sessionId === 'string') {
    for (const [targetId, sessionId] of sessions) if (sessionId === params.sessionId) sessions.delete(targetId);
  }
}

function yieldOutOfElectronDebuggerMicrotaskScope(): Promise<void> {
  return new Promise<void>((resolve) => setImmediate(resolve));
}

interface WcEntry {
  wc: DebuggerTarget;
  childSessionByTargetId: Map<string, string>;
  participants: Map<string, DebuggerParticipantHooks>;
  needsRestore: boolean;
  detachEpoch: number;
  disposing: boolean;
  reattachInFlight: Promise<boolean> | null;
  onDetachListener: (_event: unknown, reason: string) => void;
  onMessageListener: (_event: unknown, method: string, params: unknown, sessionId?: string) => void;
  onDestroyedListener: () => void;
}

export class DebuggerCoordinator {
  private readonly entries = new Map<number, WcEntry>();
  private readonly attachLocks = new Map<number, Promise<boolean>>();

  private getOrCreateEntry(wc: DebuggerTarget): WcEntry {
    const existing = this.entries.get(wc.id);
    if (existing) {
      return existing;
    }

    const entry: WcEntry = {
      wc,
      childSessionByTargetId: new Map(),
      participants: new Map(),
      needsRestore: false,
      detachEpoch: 0,
      disposing: false,
      reattachInFlight: null,
      onDetachListener: (_event, reason) => {
        if (entry.disposing) return;
        entry.detachEpoch += 1;
        entry.needsRestore = true;
        entry.childSessionByTargetId.clear();
        notifyEachIsolatingFailures(entry.participants.values(), (p) => p.onDetach?.(reason));
      },
      onMessageListener: (_event, method, params, sessionId) => {
        trackChildSession(entry.childSessionByTargetId, method, params);
        if (sessionId) {
          notifyEachIsolatingFailures(entry.participants.values(), (p) =>
            p.onChildSessionMessage?.(method, params, sessionId),
          );
          return;
        }
        notifyEachIsolatingFailures(entry.participants.values(), (p) => p.onMessage?.(method, params));
      },
      onDestroyedListener: () => {
        this.cleanupEntry(wc.id, true);
      },
    };

    wc.debugger.on('detach', entry.onDetachListener);
    wc.debugger.on('message', entry.onMessageListener);
    wc.once('destroyed', entry.onDestroyedListener);
    this.entries.set(wc.id, entry);
    return entry;
  }

  private removeDebuggerListeners(entry: WcEntry): void {
    try {
      const dbg = entry.wc.debugger;
      if (typeof dbg.off === 'function') {
        dbg.off('detach', entry.onDetachListener);
        dbg.off('message', entry.onMessageListener);
      } else if (typeof dbg.removeListener === 'function') {
        dbg.removeListener('detach', entry.onDetachListener);
        dbg.removeListener('message', entry.onMessageListener);
      }
    } catch {
      // Ignore cleanup errors on already-destroyed WebContents.
    }
  }

  private cleanupEntry(wcId: number, notifyDestroyed: boolean): void {
    const entry = this.entries.get(wcId);
    this.entries.delete(wcId);
    this.attachLocks.delete(wcId);
    if (!entry) return;

    this.removeDebuggerListeners(entry);
    if (notifyDestroyed) {
      const snapshot = Array.from(entry.participants.values());
      for (const p of snapshot) {
        try {
          p.onDestroyed?.();
        } catch {
          // Ignore participant cleanup errors.
        }
      }
    }
    entry.participants.clear();
  }

  isAttached(wc: DebuggerTarget | null | undefined): boolean {
    if (!wc || wc.isDestroyed()) return false;
    try {
      return wc.debugger.isAttached();
    } catch {
      return false;
    }
  }

  async ensureAttached(wc: DebuggerTarget): Promise<boolean> {
    if (wc.isDestroyed()) return false;
    this.getOrCreateEntry(wc);

    const existingLock = this.attachLocks.get(wc.id);
    if (existingLock) {
      return existingLock;
    }

    const lock = (async (): Promise<boolean> => {
      if (wc.isDestroyed()) return false;
      try {
        if (!wc.debugger.isAttached()) {
          wc.debugger.attach('1.3');
        }
      } catch {
        // Ignore attach errors (e.g., internal chrome:// pages or concurrent attach).
      }
      return !wc.isDestroyed() && this.isAttached(wc);
    })();

    this.attachLocks.set(wc.id, lock);
    try {
      return await lock;
    } finally {
      if (this.attachLocks.get(wc.id) === lock) {
        this.attachLocks.delete(wc.id);
      }
    }
  }

  registerParticipant(
    wc: DebuggerTarget,
    id: string,
    hooks: DebuggerParticipantHooks,
  ): () => void {
    if (wc.isDestroyed()) {
      return () => {};
    }
    const entry = this.getOrCreateEntry(wc);
    entry.participants.set(id, hooks);
    return () => {
      const cur = this.entries.get(wc.id);
      cur?.participants.delete(id);
    };
  }

  childSessionForTarget(wc: DebuggerTarget, targetId: string): string | undefined {
    return this.entries.get(wc.id)?.childSessionByTargetId.get(targetId);
  }

  async prepareChildSession(wc: DebuggerTarget, child: ChildSessionInfo): Promise<ChildSessionVerdict> {
    const participants = Array.from(this.entries.get(wc.id)?.participants.values() ?? []);
    const verdicts = await Promise.allSettled(participants.map(async (p) => p.prepareChildSessionWithinOwnDeadline?.(child)));
    const anyKeepsPaused = verdicts.some((v) => v.status === SETTLED_FULFILLED && v.value === CHILD_SESSION_VERDICT.keepPaused);
    return anyKeepsPaused ? CHILD_SESSION_VERDICT.keepPaused : CHILD_SESSION_VERDICT.resume;
  }

  async sendCommand<T = unknown>(
    wc: DebuggerTarget,
    method: string,
    params?: Record<string, unknown>,
    sessionId?: string,
  ): Promise<T> {
    if (wc.isDestroyed()) {
      throw new Error(`Cannot send CDP command ${method}: WebContents destroyed`);
    }

    const attached = await this.ensureAttached(wc);
    if (!attached) {
      throw new Error(`Cannot send CDP command ${method}: debugger not attached`);
    }

    const isElectronRuntime = Boolean(
      typeof process !== 'undefined' && process.versions && process.versions.electron,
    );
    let result: T;
    try {
      result = (await (sessionId
        ? wc.debugger.sendCommand(method, params, sessionId)
        : wc.debugger.sendCommand(method, params))) as T;
    } catch (err) {
      if (isElectronRuntime) {
        await yieldOutOfElectronDebuggerMicrotaskScope();
      }
      const entry = this.entries.get(wc.id);
      if (entry && !wc.isDestroyed() && !this.isAttached(wc)) {
        entry.detachEpoch += 1;
        entry.needsRestore = true;
      }
      const msg = err instanceof Error ? err.message : String(err);
      throw new Error(`CDP command ${method} failed: ${msg}`);
    }
    if (isElectronRuntime) {
      await yieldOutOfElectronDebuggerMicrotaskScope();
    }
    return result;
  }

  async reattachAndRestore(
    wc: DebuggerTarget,
    opts?: { force?: boolean },
  ): Promise<boolean> {
    if (wc.isDestroyed()) return false;
    const entry = this.getOrCreateEntry(wc);
    if (entry.reattachInFlight) {
      return entry.reattachInFlight;
    }

    const run = (async (): Promise<boolean> => {
      const wasAttached = this.isAttached(wc);
      const shouldRestore = Boolean(opts?.force) || !wasAttached || entry.needsRestore;
      const attached = await this.ensureAttached(wc);
      if (!attached) return false;

      if (shouldRestore) {
        const epochBeforeRestore = entry.detachEpoch;
        const snapshot = Array.from(entry.participants.values());
        await Promise.allSettled(
          snapshot.map((p) => Promise.resolve(p.onReattach?.())),
        );
        if (
          entry.detachEpoch === epochBeforeRestore &&
          !wc.isDestroyed() &&
          wc.debugger.isAttached()
        ) {
          entry.needsRestore = false;
        }
      }
      return !wc.isDestroyed() && this.isAttached(wc);
    })();

    entry.reattachInFlight = run;
    try {
      return await run;
    } finally {
      if (entry.reattachInFlight === run) {
        entry.reattachInFlight = null;
      }
    }
  }

  detach(wc: DebuggerTarget | null | undefined): void {
    if (!wc) return;
    const entry = this.entries.get(wc.id);
    if (entry) {
      entry.disposing = true;
    }
    try {
      if (!wc.isDestroyed() && wc.debugger.isAttached()) {
        wc.debugger.detach();
      }
    } catch {
      // Ignore detach errors during teardown.
    }
    this.cleanupEntry(wc.id, false);
  }
}
