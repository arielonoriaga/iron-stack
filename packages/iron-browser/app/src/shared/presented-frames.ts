import { MAX_FPS, recordOf, round1 } from './perf-trace';

export const PRESENTED_FRAME_TRACE_CATEGORIES = [
  'disabled-by-default-devtools.timeline.frame',
  'disabled-by-default-devtools.timeline',
  'devtools.timeline',
  'gpu',
  'viz',
] as const;

export interface ChromeTraceEvent {
  name: string;
  ph: string;
  ts: number;
  pid: number;
  tid?: number;
  cat?: string;
  dur?: number;
  id?: string;
  id2?: { local?: string; global?: string };
  args?: Record<string, unknown>;
}

export interface PresentedFrameSummary {
  source: 'cdp-tracing';
  fps: number;
  p50Ms: number;
  p95Ms: number;
  maxMs: number;
  presentedFrames: number;
  partialFrames: number;
  droppedFrames: number;
  windowDurationMs: number;
  gpuTaskMs: number;
  gpuTaskLabel: string;
  dataLossOccurred: boolean;
}

export type PresentedFrameOutcome =
  | { presented: PresentedFrameSummary }
  | { presented: null; reason: string };

const TRACE_EVENT = { frameReporter: 'PipelineReporter', gpuTask: 'GPUTask' } as const;
const TRACE_PHASE = { asyncBegin: 'b', asyncEnd: 'e', complete: 'X' } as const;
const FRAME_STATE = {
  presentedAll: 'STATE_PRESENTED_ALL',
  presentedPartial: 'STATE_PRESENTED_PARTIAL',
  dropped: 'STATE_DROPPED',
} as const;
const PRESENTED_RANK = 2;
const PRESENTED_FRAME_EVENT_NAMES = new Set<string>(Object.values(TRACE_EVENT));
const FRAME_STATE_RANK = new Map<string, number>([
  [FRAME_STATE.presentedAll, 3],
  [FRAME_STATE.presentedPartial, PRESENTED_RANK],
  [FRAME_STATE.dropped, 1],
]);

export function isPresentedFrameTraceEvent(event: ChromeTraceEvent): boolean {
  return PRESENTED_FRAME_EVENT_NAMES.has(event.name);
}

interface FrameReport {
  state: string;
  presentedAtUs: number | null;
}

function frameReporterArgs(event: ChromeTraceEvent): Record<string, unknown> {
  return recordOf(recordOf(event.args).chrome_frame_reporter);
}

function asyncEventKey(event: ChromeTraceEvent): string {
  return `${event.pid}:${event.id2?.local ?? event.id2?.global ?? event.id ?? ''}`;
}

function collapseFramesBySequence(events: readonly ChromeTraceEvent[], rendererPid: number): FrameReport[] {
  const openReporters = new Map<string, { frameKey: string; state: string }>();
  const frames = new Map<string, FrameReport>();
  for (const event of events) {
    if (event.name !== TRACE_EVENT.frameReporter || event.pid !== rendererPid) continue;
    if (event.ph === TRACE_PHASE.asyncBegin) {
      const reporter = frameReporterArgs(event);
      const state = typeof reporter.state === 'string' ? reporter.state : '';
      const frameKey = `${String(reporter.frame_source ?? '')}:${String(reporter.frame_sequence ?? asyncEventKey(event))}`;
      openReporters.set(asyncEventKey(event), { frameKey, state });
      continue;
    }
    if (event.ph !== TRACE_PHASE.asyncEnd) continue;
    const open = openReporters.get(asyncEventKey(event));
    if (!open) continue;
    openReporters.delete(asyncEventKey(event));
    const rank = FRAME_STATE_RANK.get(open.state);
    if (rank === undefined) continue;
    const previous = frames.get(open.frameKey);
    if (previous && (FRAME_STATE_RANK.get(previous.state) ?? 0) >= rank) continue;
    frames.set(open.frameKey, {
      state: open.state,
      presentedAtUs: rank >= PRESENTED_RANK ? event.ts : null,
    });
  }
  return [...frames.values()];
}

function percentile(sorted: readonly number[], fraction: number): number {
  return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * fraction))] ?? 0;
}

export function summarizePresentedFrames(
  events: readonly ChromeTraceEvent[],
  rendererPid: number,
  windowDurationMs: number,
  dataLossOccurred = false,
): PresentedFrameOutcome {
  const frames = collapseFramesBySequence(events, rendererPid);
  const presentedAt = frames
    .map((f) => f.presentedAtUs)
    .filter((ts): ts is number => ts !== null)
    .sort((a, b) => a - b);
  if (presentedAt.length === 0) {
    return {
      presented: null,
      reason: `no PipelineReporter presented-frame events for renderer pid ${rendererPid}`,
    };
  }
  const intervalsMs = presentedAt
    .slice(1)
    .map((ts, i) => (ts - (presentedAt[i] ?? ts)) / 1000)
    .sort((a, b) => a - b);
  const gpuTaskUs = events
    .filter(
      (e) =>
        e.name === TRACE_EVENT.gpuTask &&
        e.ph === TRACE_PHASE.complete &&
        recordOf(recordOf(e.args).data).renderer_pid === rendererPid,
    )
    .reduce((sum, e) => sum + (typeof e.dur === 'number' && e.dur > 0 ? e.dur : 0), 0);
  const window = Math.max(windowDurationMs, 1);
  return {
    presented: {
      source: 'cdp-tracing',
      fps: Math.min(MAX_FPS, round1((presentedAt.length * 1000) / window)),
      p50Ms: round1(percentile(intervalsMs, 0.5)),
      p95Ms: round1(percentile(intervalsMs, 0.95)),
      maxMs: round1(intervalsMs[intervalsMs.length - 1] ?? 0),
      presentedFrames: presentedAt.length,
      partialFrames: frames.filter((f) => f.state === FRAME_STATE.presentedPartial).length,
      droppedFrames: frames.filter((f) => f.state === FRAME_STATE.dropped).length,
      windowDurationMs: round1(windowDurationMs),
      gpuTaskMs: round1(gpuTaskUs / 1000),
      gpuTaskLabel:
        'Sum of GPU-process GPUTask durations attributed to this renderer (GPU main-thread work, not hardware shader execution time)',
      dataLossOccurred,
    },
  };
}
