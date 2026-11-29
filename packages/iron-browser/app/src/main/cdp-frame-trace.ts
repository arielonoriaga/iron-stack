import type { DebuggerCoordinator, DebuggerTarget } from './debugger-coordinator';
import {
  isPresentedFrameTraceEvent,
  PRESENTED_FRAME_TRACE_CATEGORIES,
  summarizePresentedFrames,
  type ChromeTraceEvent,
  type PresentedFrameOutcome,
} from '../shared/presented-frames';

export const MAX_RETAINED_TRACE_EVENTS = 200_000;
export const TRACE_BUFFER_SIZE_KB = 128 * 1024;
export const TRACING_COMPLETE_TIMEOUT_MS = 10_000;
const TRACING_EVENT = {
  dataCollected: 'Tracing.dataCollected',
  complete: 'Tracing.tracingComplete',
} as const;

export interface CdpFrameTraceTarget extends DebuggerTarget {
  getOSProcessId(): number;
}

let nextSessionSeq = 1;

export class CdpFrameTraceSession {
  private readonly events: ChromeTraceEvent[] = [];
  private droppedRetention = false;
  private startedAtMs = 0;
  private endedAtMs: number | null = null;
  private unregister: () => void = () => {};
  private settleComplete: (dataLoss: boolean | string) => void = () => {};
  private readonly complete = new Promise<boolean | string>((resolve) => {
    this.settleComplete = resolve;
  });
  private outcome: Promise<PresentedFrameOutcome> | null = null;
  private startFailure: string | null = null;

  private constructor(
    private readonly coordinator: DebuggerCoordinator,
    private readonly wc: CdpFrameTraceTarget,
    private readonly rendererPid: number,
    private readonly now: () => number,
  ) {}

  static async start(
    coordinator: DebuggerCoordinator,
    wc: CdpFrameTraceTarget,
    now: () => number = Date.now,
  ): Promise<CdpFrameTraceSession> {
    const session = new CdpFrameTraceSession(coordinator, wc, wc.getOSProcessId(), now);
    session.unregister = coordinator.registerParticipant(wc, `perf-trace:${wc.id}:${nextSessionSeq++}`, {
      onMessage: (method, params) => session.onMessage(method, params),
      onDetach: (reason) => session.settleComplete(`debugger detached during trace (${reason})`),
      onDestroyed: () => session.settleComplete('viewport destroyed during trace'),
    });
    try {
      await coordinator.sendCommand(wc, 'Tracing.start', {
        transferMode: 'ReportEvents',
        traceConfig: {
          recordMode: 'recordUntilFull',
          traceBufferSizeInKb: TRACE_BUFFER_SIZE_KB,
          includedCategories: [...PRESENTED_FRAME_TRACE_CATEGORIES],
        },
      });
      session.startedAtMs = now();
    } catch (err) {
      session.startFailure = `Tracing.start failed: ${err instanceof Error ? err.message : String(err)}`;
      session.unregister();
    }
    return session;
  }

  private onMessage(method: string, params: unknown): void {
    if (this.endedAtMs === null) return;
    if (method === TRACING_EVENT.dataCollected) {
      const value = (params as { value?: unknown } | null)?.value;
      if (!Array.isArray(value)) return;
      for (const event of value as ChromeTraceEvent[]) {
        if (!isPresentedFrameTraceEvent(event)) continue;
        if (this.events.length >= MAX_RETAINED_TRACE_EVENTS) {
          this.droppedRetention = true;
          return;
        }
        this.events.push(event);
      }
      return;
    }
    if (method === TRACING_EVENT.complete) {
      this.settleComplete(Boolean((params as { dataLossOccurred?: boolean } | null)?.dataLossOccurred));
    }
  }

  finish(): Promise<PresentedFrameOutcome> {
    this.outcome ??= this.collect();
    return this.outcome;
  }

  private async collect(): Promise<PresentedFrameOutcome> {
    if (this.startFailure) return { presented: null, reason: this.startFailure };
    this.endedAtMs = this.now();
    try {
      await this.coordinator.sendCommand(this.wc, 'Tracing.end');
    } catch (err) {
      this.unregister();
      return {
        presented: null,
        reason: `Tracing.end failed: ${err instanceof Error ? err.message : String(err)}`,
      };
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timedOut = new Promise<string>((resolve) => {
      timer = setTimeout(
        () => resolve(`Tracing.tracingComplete not received within ${TRACING_COMPLETE_TIMEOUT_MS}ms`),
        TRACING_COMPLETE_TIMEOUT_MS,
      );
    });
    const completion = await Promise.race([this.complete, timedOut]);
    clearTimeout(timer);
    this.unregister();
    if (typeof completion === 'string') return { presented: null, reason: completion };
    return summarizePresentedFrames(
      this.events,
      this.rendererPid,
      this.endedAtMs - this.startedAtMs,
      completion || this.droppedRetention,
    );
  }
}
