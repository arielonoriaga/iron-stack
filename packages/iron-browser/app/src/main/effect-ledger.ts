import type { WebContents } from 'electron';
import {
  DEFAULT_MAX_ENTRIES_PER_TAB,
  EffectLedgerStore,
  httpEffectCanonicalKey,
  httpEffectKeyFromDedupIdentity,
  isUpstreamHttpEffect,
  effectUrlOriginPath,
  summarizeEffects,
  toEffectTargetType,
  wsFrameCanonicalKey,
  SHARED_TARGET_TYPES,
  toPublicEffectEntry,
  type PublicEffectEntry,
  type EffectEntryPane,
  type EffectObservation,
  type EffectPane,
  type EffectTabSummary,
  type EffectTargetType,
} from '../shared/effect-ledger-core';
import type { HeaderMapInput } from '../shared/request-dedup-core';
import {
  NETWORK_ENABLE_PARAMS_IDENTICAL_FOR_EVERY_PARTICIPANT_SINCE_LAST_CALL_WINS,
  CHILD_SESSION_VERDICT,
  type ChildSessionInfo,
  type CoordinatedDebuggerClient,
  type DebuggerParticipantHooks,
  type DebuggerTarget,
} from './debugger-coordinator';

export const EFFECT_LEDGER_PARTICIPANT_ID = 'effect-ledger';
export const GESTURE_ATTRIBUTION_WINDOW_MS = 1000;
export const MAX_SOCKET_URLS_PER_VIEWPORT = 256;
export const DEFAULT_EFFECT_QUERY_LIMIT = 50;
export const MAX_EFFECT_QUERY_LIMIT = 500;

const ROOT_SESSION_ID = '';
const CDP = {
  attachedToTarget: 'Target.attachedToTarget',
  detachedFromTarget: 'Target.detachedFromTarget',
  setAutoAttach: 'Target.setAutoAttach',
  networkEnable: 'Network.enable',
  requestWillBeSent: 'Network.requestWillBeSent',
  webSocketCreated: 'Network.webSocketCreated',
  webSocketClosed: 'Network.webSocketClosed',
  webSocketFrameSent: 'Network.webSocketFrameSent',
  responseReceived: 'Network.responseReceived',
  runIfWaitingForDebugger: 'Runtime.runIfWaitingForDebugger',
} as const;
const TAB_BUS_DOMAIN = { gesture: 'gesture' } as const;
const NO_UNSUBSCRIBE = (): void => undefined;

type GestureEvent = Parameters<Parameters<GestureEventSource['subscribe']>[0]>[0];
type LedgeredEventHandler<T> = (state: ViewportLedgerState<T>, sessionId: string, params: Record<string, unknown>) => void;
const AUTO_ATTACH_PAUSED_UNTIL_NETWORK_ENABLED = { autoAttach: true, waitForDebuggerOnStart: true, flatten: true };
const AUTO_ATTACH_OFF = { autoAttach: false, waitForDebuggerOnStart: false, flatten: true };
const NETWORK_ENABLE_PARAMS = NETWORK_ENABLE_PARAMS_IDENTICAL_FOR_EVERY_PARTICIPANT_SINCE_LAST_CALL_WINS;

export type EffectLedgerDebuggerClient = CoordinatedDebuggerClient;

export interface EffectLedgerViewport {
  tabId: string;
  pane: EffectPane;
}

export interface GestureEventSource {
  subscribe(
    listener: (event: { tabId: string; domain: string; gestureSeq?: number; tsMs: number }) => void,
  ): () => void;
}

export interface EffectLedgerOptions {
  resolveViewport: (wcId: number) => EffectLedgerViewport | null;
  gestures?: GestureEventSource;
  now?: () => number;
  maxEntriesPerTab?: number;
  childPrepareTimeoutMs?: number;
}

export const DEFAULT_CHILD_PREPARE_TIMEOUT_MS = 500;

export interface EffectLedgerQueryResult {
  tabId: string;
  summary: EffectTabSummary;
  entries: PublicEffectEntry[];
  observedTargetTypes: EffectTargetType[];
  ledgeredViewports: number;
  commandFailures: Record<string, number>;
  dedupKeyMismatches: number;
  sessionDiagnostics: Record<string, number>;
  lastCommandErrors: Record<string, string>;
}

interface ViewportLedgerState<T> {
  wc: T;
  wcId: number;
  tabId: string;
  pane: EffectPane;
  desired: boolean;
  unsubscribe: (() => void) | null;
  targetTypeBySession: Map<string, EffectTargetType>;
  socketUrlByRef: Map<string, string>;
  targetIdBySession: Map<string, string>;
  pausedChildSessions: Set<string>;
}

interface CdpRequest {
  method?: unknown;
  url?: unknown;
  headers?: unknown;
  postData?: unknown;
  hasPostData?: unknown;
}

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' ? (value as Record<string, unknown>) : {};
}

function asString(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function toHeaderRecord(raw: unknown): HeaderMapInput | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined;
  const out: Record<string, string> = {};
  for (const [name, value] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof value === 'string') out[name] = value;
  }
  return out;
}

function clampQueryLimit(limit: unknown): number {
  if (typeof limit !== 'number' || !Number.isFinite(limit)) return DEFAULT_EFFECT_QUERY_LIMIT;
  return Math.min(Math.max(Math.floor(limit), 1), MAX_EFFECT_QUERY_LIMIT);
}

export class EffectLedger<T extends DebuggerTarget = WebContents> {
  private readonly store: EffectLedgerStore;
  private readonly viewports = new Map<number, ViewportLedgerState<T>>();
  private readonly syncLocks = new Map<number, Promise<void>>();
  private readonly lastGestureByTab = new Map<string, { seq: number; tsMs: number }>();
  private readonly observedTargetTypes = new Set<EffectTargetType>();
  private readonly sharedTargetOwnerById = new Map<string, { wcId: number; sessionId: string }>();
  private readonly attachedSessionsByTargetId = new Map<string, Map<number, string>>();
  private readonly commandFailuresByMethod = new Map<string, number>();
  private readonly lastCommandErrorByMethod = new Map<string, string>();
  private readonly sessionDiagnostics = new Map<string, number>();
  private readonly declinedTargetTypes = new Map<string, EffectTargetType>();
  private readonly unsubscribeGestures: () => void;
  private readonly now: () => number;

  constructor(
    private readonly coordinator: EffectLedgerDebuggerClient,
    private readonly options: EffectLedgerOptions,
  ) {
    this.store = new EffectLedgerStore(options.maxEntriesPerTab ?? DEFAULT_MAX_ENTRIES_PER_TAB);
    this.now = options.now ?? (() => Date.now());
    this.unsubscribeGestures = options.gestures?.subscribe((event) => this.rememberGesture(event)) ?? NO_UNSUBSCRIBE;
  }

  private rememberGesture(event: GestureEvent): void {
    if (event.domain !== TAB_BUS_DOMAIN.gesture || typeof event.gestureSeq !== 'number') return;
    this.lastGestureByTab.set(event.tabId, { seq: event.gestureSeq, tsMs: event.tsMs });
  }

  private readonly ledgeredEventRoutes: ReadonlyMap<string, LedgeredEventHandler<T>> = new Map<
    string,
    LedgeredEventHandler<T>
  >([
    [CDP.detachedFromTarget, (state, _sessionId, params) => this.forgetChildSession(state, asString(params.sessionId))],
    [CDP.webSocketCreated, (state, sessionId, params) => this.rememberSocketUrl(state, sessionId, params)],
    [CDP.webSocketClosed, (state, sessionId, params) => this.forgetSocketUrl(state, sessionId, params)],
    [CDP.webSocketFrameSent, (state, sessionId, params) => this.recordWsFrame(state, sessionId, params)],
    [CDP.requestWillBeSent, (state, sessionId, params) => this.recordHttpRequest(state, sessionId, params)],
    [CDP.responseReceived, (state, _sessionId, params) => this.dropIfServedByServiceWorker(state, params)],
  ]);

  isViewportLedgered(wcId: number): boolean {
    return this.viewports.get(wcId)?.desired === true;
  }

  syncViewport(wc: T | null | undefined, active: boolean): Promise<void> {
    if (!wc || wc.isDestroyed()) return Promise.resolve();
    if (!active && !this.viewports.has(wc.id)) return Promise.resolve();
    const wcId = wc.id;
    const prev = this.syncLocks.get(wcId) ?? Promise.resolve();
    const task = prev
      .catch(() => undefined)
      .then(() => (active ? this.enableViewport(wc) : this.disableViewport(wc)));
    this.syncLocks.set(wcId, task);
    return task.finally(() => {
      if (this.syncLocks.get(wcId) === task) this.syncLocks.delete(wcId);
    });
  }

  markSatisfiedByDedup(wcId: number, networkRequestId: string, dedupIdentityKey?: string): void {
    if (!this.viewports.has(wcId)) return;
    this.store.markSatisfied(
      this.requestRef(wcId, networkRequestId),
      dedupIdentityKey === undefined ? undefined : httpEffectKeyFromDedupIdentity(dedupIdentityKey),
    );
  }

  markBlockedByPolicy(wcId: number, networkRequestId: string): void {
    if (!this.viewports.has(wcId)) return;
    this.store.markBlockedByPolicy(this.requestRef(wcId, networkRequestId));
  }

  disposeWebContents(wcId: number): void {
    const state = this.viewports.get(wcId);
    if (!state) return;
    state.desired = false;
    this.viewports.delete(wcId);
    this.releaseSharedTargetsOwnedBy(wcId);
    this.resetTab(state.tabId);
    const prev = this.syncLocks.get(wcId) ?? Promise.resolve();
    const task = prev.catch(() => undefined).then(() => {
      state.unsubscribe?.();
      state.unsubscribe = null;
    });
    this.syncLocks.set(wcId, task);
    void task.finally(() => {
      if (this.syncLocks.get(wcId) === task) this.syncLocks.delete(wcId);
    });
  }

  resetTab(tabId: string): void {
    this.store.resetTab(tabId);
    this.lastGestureByTab.delete(tabId);
  }

  query(tabId: string, limit?: unknown): EffectLedgerQueryResult {
    const bounded = clampQueryLimit(limit);
    const snapshot = this.store.snapshot(tabId);
    return {
      tabId,
      summary: summarizeEffects(snapshot, bounded),
      entries: snapshot.entries.slice(-bounded).map(toPublicEffectEntry),
      observedTargetTypes: Array.from(this.observedTargetTypes).sort(),
      ledgeredViewports: Array.from(this.viewports.values()).filter((v) => v.tabId === tabId && v.desired)
        .length,
      commandFailures: Object.fromEntries(this.commandFailuresByMethod),
      dedupKeyMismatches: this.store.dedupKeyMismatches,
      sessionDiagnostics: Object.fromEntries(this.sessionDiagnostics),
      lastCommandErrors: Object.fromEntries(this.lastCommandErrorByMethod),
    };
  }

  dispose(): void {
    for (const wcId of Array.from(this.viewports.keys())) {
      this.disposeWebContents(wcId);
    }
    this.unsubscribeGestures();
    this.store.resetAll();
  }

  private requestRef(wcId: number, requestId: string): string {
    return `${wcId}:${requestId}`;
  }

  private socketRef(sessionId: string, requestId: string): string {
    return `${sessionId}:${requestId}`;
  }

  private countSessionEvent(event: string): void {
    this.sessionDiagnostics.set(event, (this.sessionDiagnostics.get(event) ?? 0) + 1);
  }

  private countCommandFailure(method: string, err: unknown): void {
    this.commandFailuresByMethod.set(method, (this.commandFailuresByMethod.get(method) ?? 0) + 1);
    this.lastCommandErrorByMethod.set(method, (err instanceof Error ? err.message : String(err)).slice(0, 300));
  }

  private releaseSharedTargetsOwnedBy(wcId: number, sessionId?: string): void {
    for (const [targetId, sessions] of this.attachedSessionsByTargetId) {
      if (sessions.has(wcId) && (sessionId === undefined || sessions.get(wcId) === sessionId)) {
        sessions.delete(wcId);
        if (sessions.size === 0) this.forgetTarget(targetId);
      }
    }
    for (const [targetId, owner] of this.sharedTargetOwnerById) {
      if (owner.wcId === wcId && (sessionId === undefined || owner.sessionId === sessionId)) {
        this.sharedTargetOwnerById.delete(targetId);
        this.handOverToAnotherAttachedViewport(targetId);
      }
    }
  }

  private forgetTarget(targetId: string): void {
    this.attachedSessionsByTargetId.delete(targetId);
    this.declinedTargetTypes.delete(targetId);
  }

  private handOverToAnotherAttachedViewport(targetId: string): void {
    for (const [wcId, sessionId] of this.attachedSessionsByTargetId.get(targetId) ?? []) {
      const heir = this.viewports.get(wcId);
      if (!heir || !heir.desired || heir.wc.isDestroyed()) continue;
      const targetType = heir.targetTypeBySession.get(sessionId) ?? this.declinedTargetTypes.get(targetId) ?? 'other';
      this.sharedTargetOwnerById.set(targetId, { wcId, sessionId });
      heir.targetTypeBySession.set(sessionId, targetType);
      this.countSessionEvent(`handedOver:${targetType}`);
      void this.send(heir.wc, CDP.networkEnable, { ...NETWORK_ENABLE_PARAMS }, sessionId);
      return;
    }
  }

  private tabsSharingTarget(state: ViewportLedgerState<T>, sessionId: string): string[] {
    const tabs = new Set<string>([state.tabId]);
    const targetId = state.targetIdBySession.get(sessionId);
    for (const wcId of (targetId && this.attachedSessionsByTargetId.get(targetId)?.keys()) || []) {
      const viewport = this.viewports.get(wcId);
      if (viewport?.desired) tabs.add(viewport.tabId);
    }
    return Array.from(tabs);
  }

  private recordForEveryAttributedTab(
    state: ViewportLedgerState<T>,
    sessionId: string,
    observe: (tabId: string, pane: EffectEntryPane, gestureSeq: number | null) => EffectObservation,
  ): void {
    const targetType = this.targetTypeOf(state, sessionId);
    const tsMs = this.now();
    if (!SHARED_TARGET_TYPES.has(targetType)) {
      this.store.record(observe(state.tabId, state.pane, this.currentGestureSeq(state.tabId, tsMs)));
      return;
    }
    for (const tabId of this.tabsSharingTarget(state, sessionId)) {
      this.store.record(observe(tabId, 'shared', this.currentGestureSeq(tabId, tsMs)));
    }
  }

  private async send(wc: T, method: string, params: Record<string, unknown>, sessionId?: string): Promise<boolean> {
    try {
      await this.coordinator.sendCommand(wc, method, params, sessionId);
      return true;
    } catch (err) {
      this.countCommandFailure(method, err);
      return false;
    }
  }

  private async enableViewport(wc: T): Promise<void> {
    const viewport = this.options.resolveViewport(wc.id);
    if (!viewport || wc.isDestroyed()) return;
    let state = this.viewports.get(wc.id);
    if (!state) {
      state = {
        wc,
        wcId: wc.id,
        tabId: viewport.tabId,
        pane: viewport.pane,
        desired: true,
        unsubscribe: null,
        targetTypeBySession: new Map(),
        socketUrlByRef: new Map(),
        targetIdBySession: new Map(),
        pausedChildSessions: new Set(),
      };
      this.viewports.set(wc.id, state);
    }
    state.desired = true;
    state.tabId = viewport.tabId;
    state.pane = viewport.pane;
    if (!state.unsubscribe) {
      state.unsubscribe = this.coordinator.registerParticipant(wc, EFFECT_LEDGER_PARTICIPANT_ID, this.hooksFor(wc));
    }
    if (!(await this.coordinator.ensureAttached(wc)) || !state.desired) return;
    await this.attachRootSession(wc, state);
  }

  private async attachRootSession(wc: T, state: ViewportLedgerState<T>): Promise<void> {
    this.observedTargetTypes.add('page');
    await this.send(wc, CDP.networkEnable, { ...NETWORK_ENABLE_PARAMS });
    if (!state.desired) return;
    await this.send(wc, CDP.setAutoAttach, AUTO_ATTACH_PAUSED_UNTIL_NETWORK_ENABLED);
  }

  private async disableViewport(wc: T): Promise<void> {
    const state = this.viewports.get(wc.id);
    if (!state) return;
    state.desired = false;
    if (!wc.isDestroyed()) {
      await this.turnAutoAttachOffRetryingOnce(wc);
      await this.resumePausedChildren(wc, state);
    }
    if (state.desired) return;
    state.unsubscribe?.();
    state.unsubscribe = null;
    state.targetTypeBySession.clear();
    state.socketUrlByRef.clear();
    state.targetIdBySession.clear();
    this.releaseSharedTargetsOwnedBy(wc.id);
  }

  private async turnAutoAttachOffRetryingOnce(wc: T): Promise<void> {
    if (await this.send(wc, CDP.setAutoAttach, AUTO_ATTACH_OFF)) return;
    if (this.coordinator.isAttached(wc)) await this.send(wc, CDP.setAutoAttach, AUTO_ATTACH_OFF);
  }

  private async resumePausedChildren(wc: T, state: ViewportLedgerState<T>): Promise<void> {
    for (const childSessionId of Array.from(state.pausedChildSessions)) {
      state.pausedChildSessions.delete(childSessionId);
      await this.send(wc, CDP.runIfWaitingForDebugger, {}, childSessionId);
    }
  }

  private hooksFor(wc: T): DebuggerParticipantHooks {
    return {
      onMessage: (method, params) => this.handleMessage(wc, ROOT_SESSION_ID, method, params),
      onChildSessionMessage: (method, params, sessionId) =>
        this.handleMessage(wc, sessionId, method, params),
      onDetach: () => {
        const state = this.viewports.get(wc.id);
        state?.targetTypeBySession.clear();
        state?.socketUrlByRef.clear();
        this.releaseSharedTargetsOwnedBy(wc.id);
      },
      onReattach: async () => {
        const state = this.viewports.get(wc.id);
        if (state?.desired === true && !wc.isDestroyed()) {
          await this.attachRootSession(wc, state);
        }
      },
      onDestroyed: () => this.disposeWebContents(wc.id),
    };
  }

  private handleMessage(wc: T, sessionId: string, method: string, rawParams: unknown): void {
    const state = this.viewports.get(wc.id);
    const params = asRecord(rawParams);
    if (method === CDP.attachedToTarget) {
      this.handleChildAttached(wc, state?.desired === true ? state : null, params);
      return;
    }
    const ledgered = this.ledgeredStateFor(state, sessionId, method);
    if (ledgered) this.ledgeredEventRoutes.get(method)?.(ledgered, sessionId, params);
  }

  private ledgeredStateFor(
    state: ViewportLedgerState<T> | undefined,
    sessionId: string,
    method: string,
  ): ViewportLedgerState<T> | null {
    if (!state || !state.desired) return null;
    if (sessionId === ROOT_SESSION_ID || state.targetTypeBySession.has(sessionId)) return state;
    this.countSessionEvent(`unledgeredSession:${method}`);
    return null;
  }

  private forgetChildSession(state: ViewportLedgerState<T>, childSessionId: string): void {
    this.countSessionEvent(`detached:${this.targetTypeOf(state, childSessionId)}`);
    state.targetTypeBySession.delete(childSessionId);
    state.targetIdBySession.delete(childSessionId);
    state.pausedChildSessions.delete(childSessionId);
    this.releaseSharedTargetsOwnedBy(state.wcId, childSessionId);
  }

  private forgetSocketUrl(state: ViewportLedgerState<T>, sessionId: string, params: Record<string, unknown>): void {
    state.socketUrlByRef.delete(this.socketRef(sessionId, asString(params.requestId)));
  }

  private handleChildAttached(
    wc: T,
    state: ViewportLedgerState<T> | null,
    params: Record<string, unknown>,
  ): void {
    const childSessionId = asString(params.sessionId);
    if (!childSessionId) return;
    const pausedUntilResumed = params.waitingForDebugger === true;
    const targetInfo = asRecord(params.targetInfo);
    const targetType = toEffectTargetType(targetInfo.type);
    this.observedTargetTypes.add(targetType);
    const targetId = asString(targetInfo.targetId);
    const ledgered = state !== null && this.registerChildSession(state, childSessionId, targetType, targetId);
    this.countSessionEvent(`${ledgered ? 'attached' : 'declined'}:${targetType}`);
    if (pausedUntilResumed) state?.pausedChildSessions.add(childSessionId);
    const child = { sessionId: childSessionId, targetType: asString(targetInfo.type), targetId, url: asString(targetInfo.url) };
    void this.prepareChildSessionThenResume(wc, state, child, ledgered, pausedUntilResumed);
  }

  private registerChildSession(
    state: ViewportLedgerState<T>,
    childSessionId: string,
    targetType: EffectTargetType,
    targetId: string,
  ): boolean {
    if (targetId) {
      state.targetIdBySession.set(childSessionId, targetId);
      this.noteAttachedSession(targetId, state.wcId, childSessionId);
    }
    const claimed = this.claimTargetForThisViewport(state.wcId, childSessionId, targetId);
    if (claimed) state.targetTypeBySession.set(childSessionId, targetType);
    else this.declinedTargetTypes.set(targetId, targetType);
    return claimed;
  }

  private async prepareChildSessionThenResume(
    wc: T,
    state: ViewportLedgerState<T> | null,
    child: ChildSessionInfo,
    ledgered: boolean,
    pausedUntilResumed: boolean,
  ): Promise<void> {
    const childSessionId = child.sessionId;
    const otherParticipantsVerdict = this.coordinator.prepareChildSession?.(wc, child) ?? Promise.resolve(CHILD_SESSION_VERDICT.resume);
    const ownNetwork = ledgered ? this.enableChildNetwork(wc, childSessionId) : Promise.resolve();
    await this.settleWithinChildPrepareBudget(ownNetwork);
    const verdict = await otherParticipantsVerdict.catch(() => CHILD_SESSION_VERDICT.resume);
    if (!pausedUntilResumed) return;
    if (verdict === CHILD_SESSION_VERDICT.keepPaused) {
      this.countSessionEvent('heldPausedByParticipant');
      return;
    }
    if (state && !state.pausedChildSessions.delete(childSessionId)) return;
    await this.send(wc, CDP.runIfWaitingForDebugger, {}, childSessionId);
  }

  private async enableChildNetwork(wc: T, childSessionId: string): Promise<void> {
    await this.send(wc, CDP.networkEnable, { ...NETWORK_ENABLE_PARAMS }, childSessionId);
    await this.send(wc, CDP.setAutoAttach, AUTO_ATTACH_PAUSED_UNTIL_NETWORK_ENABLED, childSessionId);
  }

  private async settleWithinChildPrepareBudget(work: Promise<void>): Promise<void> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const budget = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, this.options.childPrepareTimeoutMs ?? DEFAULT_CHILD_PREPARE_TIMEOUT_MS);
    });
    try {
      await Promise.race([work, budget]);
    } finally {
      clearTimeout(timer);
    }
  }

  private dropIfServedByServiceWorker(state: ViewportLedgerState<T>, params: Record<string, unknown>): void {
    if (asRecord(params.response).fromServiceWorker !== true) return;
    const requestId = asString(params.requestId);
    if (requestId && this.store.discardServedWithoutUpstream(this.requestRef(state.wcId, requestId))) {
      this.countSessionEvent('servedByServiceWorker');
    }
  }

  private noteAttachedSession(targetId: string, wcId: number, sessionId: string): void {
    let sessions = this.attachedSessionsByTargetId.get(targetId);
    if (!sessions) {
      sessions = new Map();
      this.attachedSessionsByTargetId.set(targetId, sessions);
    }
    sessions.set(wcId, sessionId);
  }

  private claimTargetForThisViewport(wcId: number, sessionId: string, targetId: string): boolean {
    if (!targetId) return true;
    const owner = this.sharedTargetOwnerById.get(targetId);
    if (owner && owner.wcId !== wcId && this.viewports.get(owner.wcId)?.desired === true) {
      return false;
    }
    this.sharedTargetOwnerById.set(targetId, { wcId, sessionId });
    return true;
  }

  private targetTypeOf(state: ViewportLedgerState<T>, sessionId: string): EffectTargetType {
    if (sessionId === ROOT_SESSION_ID) return 'page';
    return state.targetTypeBySession.get(sessionId) ?? 'other';
  }

  gestureSeqNow(tabId: string): number | null {
    return this.currentGestureSeq(tabId, this.now());
  }

  private currentGestureSeq(tabId: string, tsMs: number): number | null {
    const gesture = this.lastGestureByTab.get(tabId);
    return gesture && tsMs - gesture.tsMs <= GESTURE_ATTRIBUTION_WINDOW_MS ? gesture.seq : null;
  }

  private rememberSocketUrl(state: ViewportLedgerState<T>, sessionId: string, params: Record<string, unknown>): void {
    const requestId = asString(params.requestId);
    if (!requestId) return;
    state.socketUrlByRef.set(this.socketRef(sessionId, requestId), asString(params.url));
    if (state.socketUrlByRef.size > MAX_SOCKET_URLS_PER_VIEWPORT) {
      const oldest = state.socketUrlByRef.keys().next().value;
      if (oldest !== undefined) state.socketUrlByRef.delete(oldest);
    }
  }

  private recordWsFrame(state: ViewportLedgerState<T>, sessionId: string, params: Record<string, unknown>): void {
    const url = state.socketUrlByRef.get(this.socketRef(sessionId, asString(params.requestId))) ?? '';
    const payload = asString(asRecord(params.response).payloadData);
    const targetType = this.targetTypeOf(state, sessionId);
    const tsMs = this.now();
    this.recordForEveryAttributedTab(state, sessionId, (tabId, pane, gestureSeq) => ({
      tabId,
      pane,
      targetType,
      kind: 'ws_frame',
      method: 'WS',
      url: effectUrlOriginPath(url),
      resourceType: 'WebSocket',
      canonicalKey: wsFrameCanonicalKey(url, payload),
      gestureSeq,
      tsMs,
    }));
  }

  private recordHttpRequest(
    state: ViewportLedgerState<T>,
    sessionId: string,
    params: Record<string, unknown>,
  ): void {
    const request = asRecord(params.request) as CdpRequest;
    const method = asString(request.method) || 'GET';
    const resourceType = asString(params.type);
    this.countSessionEvent(`request:${this.targetTypeOf(state, sessionId)}`);
    if (!isUpstreamHttpEffect(method, resourceType)) return;
    const requestId = asString(params.requestId);
    const url = asString(request.url);
    const tsMs = this.now();
    const targetType = this.targetTypeOf(state, sessionId);
    const hasPostData = request.hasPostData === true;
    const postData = typeof request.postData === 'string' ? request.postData : undefined;
    const requestRef = requestId ? this.requestRef(state.wcId, requestId) : undefined;
    this.recordForEveryAttributedTab(state, sessionId, (tabId, pane, gestureSeq) => ({
      tabId,
      pane,
      targetType,
      kind: 'http',
      method: method.toUpperCase(),
      url: effectUrlOriginPath(url),
      resourceType,
      canonicalKey: httpEffectCanonicalKey({
        method,
        url,
        resourceType,
        postData,
        hasPostData,
        requestHeaders: toHeaderRecord(request.headers),
      }),
      gestureSeq,
      tsMs,
      requestRef,
    }));
  }
}
