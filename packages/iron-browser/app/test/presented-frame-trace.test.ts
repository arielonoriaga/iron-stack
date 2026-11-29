import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import {
  isPresentedFrameTraceEvent,
  PRESENTED_FRAME_TRACE_CATEGORIES,
  summarizePresentedFrames,
  type ChromeTraceEvent,
} from '../src/shared/presented-frames';
import { CdpFrameTraceSession, type CdpFrameTraceTarget } from '../src/main/cdp-frame-trace';
import { DebuggerCoordinator } from '../src/main/debugger-coordinator';
import { EventEmitter } from 'node:events';

const chromium134 = JSON.parse(
  readFileSync(resolve(import.meta.dir, 'fixtures/cdp-trace-chromium134-webgl.json'), 'utf8'),
) as { rendererPid: number; events: ChromeTraceEvent[] };
const BROWSER_PID = 2620895;

function reporter(
  ph: 'b' | 'e',
  local: string,
  ts: number,
  state?: string,
  frameSequence?: number,
): ChromeTraceEvent {
  return {
    name: 'PipelineReporter',
    ph,
    ts,
    pid: 7,
    id2: { local },
    args: ph === 'b' ? { chrome_frame_reporter: { state, frame_sequence: frameSequence, frame_source: 1 } } : {},
  };
}

describe('presented-frame summary from Chromium 134 CDP trace events', () => {
  test('the recorded WebGL trace yields presented, dropped and GPU-task numbers for the renderer only', () => {
    const outcome = summarizePresentedFrames(chromium134.events, chromium134.rendererPid, 1000);
    if (!outcome.presented) throw new Error(outcome.reason);
    expect(outcome.presented.source).toBe('cdp-tracing');
    expect(outcome.presented.presentedFrames).toBe(76);
    expect(outcome.presented.droppedFrames).toBe(6);
    expect(outcome.presented.partialFrames).toBe(0);
    expect(outcome.presented.fps).toBe(76);
    expect(outcome.presented.p50Ms).toBeGreaterThan(8);
    expect(outcome.presented.p50Ms).toBeLessThan(20);
    expect(outcome.presented.p95Ms).toBeGreaterThanOrEqual(outcome.presented.p50Ms);
    expect(outcome.presented.maxMs).toBeGreaterThanOrEqual(outcome.presented.p95Ms);
    expect(outcome.presented.gpuTaskMs).toBe(32.4);
    expect(outcome.presented.dataLossOccurred).toBe(false);
  });

  test('browser-UI compositor reporters are not attributed to the page', () => {
    const outcome = summarizePresentedFrames(chromium134.events, BROWSER_PID, 1000);
    expect(outcome.presented?.presentedFrames ?? 0).toBeLessThan(5);
  });

  test('a renderer with no presented frames reports null with a reason instead of zeros', () => {
    const outcome = summarizePresentedFrames(chromium134.events, 424242, 1000);
    expect(outcome.presented).toBeNull();
    expect(outcome).toHaveProperty('reason', expect.stringContaining('424242'));
  });

  test('a forked partial reporter on an already-presented sequence counts as one frame', () => {
    const outcome = summarizePresentedFrames(
      [
        reporter('b', '0x1', 0, 'STATE_PRESENTED_ALL', 1),
        reporter('b', '0x2', 0, 'STATE_PRESENTED_PARTIAL', 1),
        reporter('e', '0x2', 16_000),
        reporter('e', '0x1', 16_600),
        reporter('b', '0x3', 16_600, 'STATE_PRESENTED_PARTIAL', 2),
        reporter('e', '0x3', 33_300),
        reporter('b', '0x4', 33_300, 'STATE_DROPPED', 3),
        reporter('e', '0x4', 50_000),
        reporter('b', '0x5', 50_000, 'STATE_NO_UPDATE_DESIRED', 4),
        reporter('e', '0x5', 66_000),
        reporter('b', '0x6', 66_000, 'STATE_PRESENTED_ALL', 5),
      ],
      7,
      100,
    );
    if (!outcome.presented) throw new Error(outcome.reason);
    expect(outcome.presented.presentedFrames).toBe(2);
    expect(outcome.presented.partialFrames).toBe(1);
    expect(outcome.presented.droppedFrames).toBe(1);
    expect(outcome.presented.p50Ms).toBe(16.7);
    expect(outcome.presented.fps).toBe(20);
  });

  test('only frame reporters and GPU tasks are retained while collecting', () => {
    const kept = chromium134.events.filter(isPresentedFrameTraceEvent).map((e) => e.name);
    expect(new Set(kept)).toEqual(new Set(['PipelineReporter', 'GPUTask']));
    expect(isPresentedFrameTraceEvent({ name: 'RunTask', ph: 'X', ts: 0, pid: 1 })).toBe(false);
  });

  test('the requested categories include the frame, timeline, gpu and viz sources', () => {
    expect(PRESENTED_FRAME_TRACE_CATEGORIES).toEqual(
      expect.arrayContaining([
        'disabled-by-default-devtools.timeline.frame',
        'devtools.timeline',
        'gpu',
        'viz',
      ]),
    );
  });
});

class FakeTraceDebugger extends EventEmitter {
  attached = true;
  commands: string[] = [];
  onCommand: (method: string) => unknown = () => ({});
  isAttached() {
    return this.attached;
  }
  attach() {
    this.attached = true;
  }
  detach() {
    this.attached = false;
  }
  async sendCommand(method: string) {
    this.commands.push(method);
    return this.onCommand(method);
  }
}

function fakeTarget(pid: number) {
  const dbg = new FakeTraceDebugger();
  const wc = Object.assign(new EventEmitter(), {
    id: 9,
    debugger: dbg,
    isDestroyed: () => false,
    getOSProcessId: () => pid,
  });
  return { wc: wc as unknown as CdpFrameTraceTarget, dbg };
}

describe('CDP frame trace session', () => {
  test('collects streamed events after Tracing.end and summarizes the measured renderer', async () => {
    const { wc, dbg } = fakeTarget(chromium134.rendererPid);
    let clock = 0;
    dbg.onCommand = (method) => {
      if (method === 'Tracing.end') {
        setTimeout(() => {
          dbg.emit('message', {}, 'Tracing.dataCollected', { value: chromium134.events.slice(0, 200) });
          dbg.emit('message', {}, 'Tracing.dataCollected', { value: chromium134.events.slice(200) });
          dbg.emit('message', {}, 'Tracing.tracingComplete', { dataLossOccurred: false });
        }, 0);
      }
      return {};
    };
    const session = await CdpFrameTraceSession.start(new DebuggerCoordinator(), wc, () => clock);
    clock = 1000;
    const outcome = await session.finish();
    expect(await session.finish()).toBe(outcome);
    expect(dbg.commands.filter((c) => c === 'Tracing.end')).toHaveLength(1);
    expect(outcome.presented?.presentedFrames).toBe(76);
    expect(outcome.presented?.windowDurationMs).toBe(1000);
  });

  test('a Tracing.start failure is reported as presented null with its reason, never fabricated', async () => {
    const { wc, dbg } = fakeTarget(1);
    dbg.onCommand = (method) => {
      if (method === 'Tracing.start') throw new Error('Tracing is already started');
      return {};
    };
    const session = await CdpFrameTraceSession.start(new DebuggerCoordinator(), wc);
    const outcome = await session.finish();
    expect(outcome.presented).toBeNull();
    expect(outcome).toHaveProperty('reason', expect.stringContaining('Tracing is already started'));
    expect(dbg.commands).not.toContain('Tracing.end');
  });

  test('buffer data loss is surfaced on the summary', async () => {
    const { wc, dbg } = fakeTarget(chromium134.rendererPid);
    dbg.onCommand = (method) => {
      if (method === 'Tracing.end') {
        setTimeout(() => {
          dbg.emit('message', {}, 'Tracing.dataCollected', { value: chromium134.events });
          dbg.emit('message', {}, 'Tracing.tracingComplete', { dataLossOccurred: true });
        }, 0);
      }
      return {};
    };
    const session = await CdpFrameTraceSession.start(new DebuggerCoordinator(), wc);
    expect((await session.finish()).presented?.dataLossOccurred).toBe(true);
  });

  test('two sessions on one pane keep their own participant and ignore completions sent before their own end', async () => {
    const { wc, dbg } = fakeTarget(chromium134.rendererPid);
    const coordinator = new DebuggerCoordinator();
    dbg.onCommand = (method) => {
      if (method === 'Tracing.end') {
        setTimeout(() => {
          dbg.emit('message', {}, 'Tracing.dataCollected', { value: chromium134.events });
          dbg.emit('message', {}, 'Tracing.tracingComplete', { dataLossOccurred: false });
        }, 0);
      }
      return {};
    };
    const first = await CdpFrameTraceSession.start(coordinator, wc);
    const second = await CdpFrameTraceSession.start(coordinator, wc);
    dbg.emit('message', {}, 'Tracing.tracingComplete', { dataLossOccurred: true });
    expect((await first.finish()).presented?.presentedFrames).toBe(76);
    const secondOutcome = await second.finish();
    expect(secondOutcome.presented?.presentedFrames).toBe(76);
    expect(secondOutcome.presented?.dataLossOccurred).toBe(false);
  });
});
