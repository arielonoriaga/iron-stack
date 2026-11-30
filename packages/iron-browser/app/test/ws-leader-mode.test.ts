import { afterEach, describe, expect, mock, test } from 'bun:test';
import { EventEmitter } from 'node:events';

class FakeIpc extends EventEmitter {}
const ipc = new FakeIpc();
mock.module('electron', () => ({ ipcMain: ipc }));

import { DebuggerCoordinator } from '../src/main/debugger-coordinator';
import type { SlotClock } from '../src/main/leader-follower-matcher';
import { FOLLOWER_POLICY, REPLICATION_ROLE, type DivergenceReport, type FollowerDeadlinePolicy } from '../src/main/request-dedup';
import type { MuxWebContents, WsMuxViewportContext, WsSseMux as WsSseMuxInstance } from '../src/main/ws-sse-mux';
import { FollowerOpenParking, WS_FRAME_VERDICT, WsLeaderFrameGate } from '../src/main/ws-leader-gate';
import { WS_REJECT_CAP_CLOSE_CODE, WS_SSE_MUX_IPC_CHANNELS, type MainToMuxMessage } from '../src/shared/ws-sse-mux-core';

const { WsSseMux } = await import('../src/main/ws-sse-mux');

const DEADLINE_MS = 8000;
const ORIGIN = 'https://app.example.com';
const UPSTREAM_SEND = 'mux-ws-send-upstream';
const GRANT = 'mux-grant';
const LEADER_PANE = 'landscape';

class ManualClock implements SlotClock {
  private nowMs = 1_000;
  private seq = 0;
  private readonly timers = new Map<number, { at: number; fn: () => void }>();

  now(): number {
    return this.nowMs;
  }

  schedule(fn: () => void, ms: number): number {
    this.seq += 1;
    this.timers.set(this.seq, { at: this.nowMs + ms, fn });
    return this.seq;
  }

  cancel(timer: unknown): void {
    this.timers.delete(timer as number);
  }

  pendingCount(): number {
    return this.timers.size;
  }

  async advance(ms: number): Promise<void> {
    this.nowMs += ms;
    const due = [...this.timers].filter(([, t]) => t.at <= this.nowMs).sort((a, b) => a[1].at - b[1].at);
    for (const [id, t] of due) {
      this.timers.delete(id);
      t.fn();
    }
    await flush();
  }
}

async function flush(): Promise<void> {
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
}

let nextWcId = 500;

class FakeWc extends EventEmitter implements MuxWebContents {
  readonly id = nextWcId++;
  readonly debugger = { isAttached: () => false, attach: () => undefined, detach: () => undefined, sendCommand: async () => ({}), on: () => undefined, removeListener: () => undefined };
  mainFrame = { origin: ORIGIN };
  sent: MainToMuxMessage[] = [];

  isDestroyed(): boolean {
    return false;
  }

  send(_channel: string, msg: MainToMuxMessage): void {
    this.sent.push(msg);
  }

  upstreamSends(): MainToMuxMessage[] {
    return this.sent.filter((m) => m.type === UPSTREAM_SEND);
  }
}

function leaderRig(policy: FollowerDeadlinePolicy = FOLLOWER_POLICY.failClosed) {
  const clock = new ManualClock();
  const landscape = new FakeWc();
  const portrait = new FakeWc();
  const divergences: DivergenceReport[] = [];
  const ctx = (wc: FakeWc, role: 'landscape' | 'portrait', paired: FakeWc): WsMuxViewportContext => ({
    tabId: 'tab-l',
    role,
    active: true,
    wc,
    pairedWc: paired,
    getOrigin: (w) => w.mainFrame?.origin ?? null,
    replication: {
      role: role === LEADER_PANE ? REPLICATION_ROLE.leader : REPLICATION_ROLE.follower,
      followerPolicy: policy,
      followerDeadlineMs: DEADLINE_MS,
    },
  });
  const contexts = new Map<number, WsMuxViewportContext>([
    [landscape.id, ctx(landscape, 'landscape', portrait)],
    [portrait.id, ctx(portrait, 'portrait', landscape)],
  ]);
  const mux = new WsSseMux(new DebuggerCoordinator(), (id) => contexts.get(id) ?? null, {
    now: () => clock.now(),
    clock,
    ipc,
    onFollowerDivergence: (report) => divergences.push(report),
  });
  const emit = (wc: FakeWc, payload: Record<string, unknown>) =>
    ipc.emit(WS_SSE_MUX_IPC_CHANNELS.TO_MAIN, { sender: { id: wc.id }, senderFrame: wc.mainFrame }, payload);
  const open = (wc: FakeWc, socket: string) => emit(wc, { type: 'ws-open', clientSocketId: socket, url: '/feed' });
  const upstreamOpen = (wc: FakeWc, socket: string) =>
    emit(wc, { type: 'upstream-ws-open', clientSocketId: socket, protocol: '', extensions: '' });
  const send = (wc: FakeWc, socket: string, data: string) =>
    emit(wc, { type: 'ws-send', clientSocketId: socket, isBinary: false, data });
  return { clock, landscape, portrait, divergences, mux, open, upstreamOpen, send };
}

const grantOf = (wc: FakeWc) => wc.sent.find((m) => m.type === GRANT);

describe('leader-mode WebSocket ownership', () => {
  let mux: WsSseMuxInstance | null = null;
  afterEach(() => {
    mux?.dispose();
    mux = null;
  });

  test('a follower socket opened first waits for the leader socket and joins it as a follower', async () => {
    const rig = leaderRig();
    mux = rig.mux;
    rig.open(rig.portrait, 'p1');
    expect(grantOf(rig.portrait)).toBeUndefined();
    await rig.clock.advance(1500);
    rig.open(rig.landscape, 'l1');
    expect(grantOf(rig.landscape)).toMatchObject({ role: 'owner' });
    expect(grantOf(rig.portrait)).toMatchObject({ role: 'follower', alreadyOpen: false });
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.divergences).toEqual([]);
  });

  test('a follower socket the leader never opens is rejected under fail-closed and reported', async () => {
    const rig = leaderRig(FOLLOWER_POLICY.failClosed);
    mux = rig.mux;
    rig.open(rig.portrait, 'p1');
    await rig.clock.advance(DEADLINE_MS);
    expect(grantOf(rig.portrait)).toMatchObject({ role: 'reject', code: WS_REJECT_CAP_CLOSE_CODE });
    expect(rig.divergences).toHaveLength(1);
    expect(rig.divergences[0]).toMatchObject({ method: 'WS', policy: FOLLOWER_POLICY.failClosed, wcId: rig.portrait.id });
  });

  test('a follower socket the leader never opens owns its own channel under fail-open', async () => {
    const rig = leaderRig(FOLLOWER_POLICY.failOpen);
    mux = rig.mux;
    rig.open(rig.portrait, 'p1');
    await rig.clock.advance(DEADLINE_MS);
    expect(grantOf(rig.portrait)).toMatchObject({ role: 'owner' });
    expect(rig.divergences).toHaveLength(1);
  });

  test('a waiting follower socket is dropped when its viewport is torn down', async () => {
    const rig = leaderRig(FOLLOWER_POLICY.failOpen);
    mux = rig.mux;
    rig.open(rig.portrait, 'p1');
    rig.mux.handleViewportTeardown(rig.portrait.id);
    await rig.clock.advance(DEADLINE_MS);
    expect(grantOf(rig.portrait)).toBeUndefined();
    expect(rig.divergences).toEqual([]);
    expect(rig.clock.pendingCount()).toBe(0);
  });

  test('dispose cancels waiting sockets and pending follower frames', async () => {
    const rig = leaderRig();
    rig.open(rig.landscape, 'l1');
    rig.open(rig.portrait, 'p1');
    rig.upstreamOpen(rig.landscape, 'l1');
    rig.open(rig.portrait, 'p2-other');
    ipc.emit(WS_SSE_MUX_IPC_CHANNELS.TO_MAIN, { sender: { id: rig.portrait.id }, senderFrame: rig.portrait.mainFrame }, { type: 'ws-open', clientSocketId: 'p3', url: '/other' });
    rig.send(rig.portrait, 'p1', 'pending');
    await flush();
    expect(rig.clock.pendingCount()).toBeGreaterThan(0);
    rig.mux.dispose();
    expect(rig.clock.pendingCount()).toBe(0);
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.divergences).toEqual([]);
  });

  test('a follower socket closed while waiting is forgotten', async () => {
    const rig = leaderRig();
    mux = rig.mux;
    rig.open(rig.portrait, 'p1');
    ipc.emit(WS_SSE_MUX_IPC_CHANNELS.TO_MAIN, { sender: { id: rig.portrait.id }, senderFrame: rig.portrait.mainFrame }, { type: 'ws-close', clientSocketId: 'p1' });
    await rig.clock.advance(DEADLINE_MS);
    expect(grantOf(rig.portrait)).toBeUndefined();
    expect(rig.divergences).toEqual([]);
  });
});

describe('leader-mode outbound WebSocket frames', () => {
  let mux: WsSseMuxInstance | null = null;
  afterEach(() => {
    mux?.dispose();
    mux = null;
  });

  async function openPair(policy: FollowerDeadlinePolicy = FOLLOWER_POLICY.failClosed) {
    const rig = leaderRig(policy);
    mux = rig.mux;
    rig.open(rig.landscape, 'l1');
    rig.open(rig.portrait, 'p1');
    rig.upstreamOpen(rig.landscape, 'l1');
    await flush();
    return rig;
  }

  test('a follower frame sent before the leader frame waits and is satisfied by it', async () => {
    const rig = await openPair();
    rig.send(rig.portrait, 'p1', 'bet-5');
    await rig.clock.advance(3000);
    expect(rig.landscape.upstreamSends()).toHaveLength(0);
    rig.send(rig.landscape, 'l1', 'bet-5');
    await flush();
    expect(rig.landscape.upstreamSends()).toHaveLength(1);
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.landscape.upstreamSends()).toHaveLength(1);
    expect(rig.divergences).toEqual([]);
  });

  test('timer frames drifting beyond the old 1500 ms window still go upstream once per beat', async () => {
    const rig = await openPair();
    for (let beat = 1; beat <= 5; beat += 1) {
      rig.send(rig.landscape, 'l1', 'hb-' + beat);
      await rig.clock.advance(3000);
      rig.send(rig.portrait, 'p1', 'hb-' + beat);
      await flush();
    }
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.landscape.upstreamSends()).toHaveLength(5);
    expect(rig.divergences).toEqual([]);
  });

  test('repeated identical frames are matched one for one', async () => {
    const rig = await openPair();
    rig.send(rig.landscape, 'l1', 'ping');
    rig.send(rig.landscape, 'l1', 'ping');
    rig.send(rig.portrait, 'p1', 'ping');
    rig.send(rig.portrait, 'p1', 'ping');
    rig.send(rig.portrait, 'p1', 'ping');
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.landscape.upstreamSends()).toHaveLength(2);
    expect(rig.divergences).toHaveLength(1);
  });

  test('a follower-only frame is dropped under fail-closed and sent under fail-open', async () => {
    const closed = await openPair(FOLLOWER_POLICY.failClosed);
    closed.send(closed.portrait, 'p1', 'only-portrait');
    await closed.clock.advance(DEADLINE_MS);
    expect(closed.landscape.upstreamSends()).toHaveLength(0);
    expect(closed.divergences[0]).toMatchObject({ method: 'WS', policy: FOLLOWER_POLICY.failClosed });
    mux?.dispose();

    const open = await openPair(FOLLOWER_POLICY.failOpen);
    open.send(open.portrait, 'p1', 'only-portrait');
    await open.clock.advance(DEADLINE_MS);
    expect(open.landscape.upstreamSends()).toHaveLength(1);
    expect(open.divergences).toHaveLength(1);
  });

  test('a follower frame pending when the channel closes is neither sent nor reported', async () => {
    const rig = await openPair(FOLLOWER_POLICY.failOpen);
    rig.send(rig.portrait, 'p1', 'late');
    ipc.emit(WS_SSE_MUX_IPC_CHANNELS.TO_MAIN, { sender: { id: rig.landscape.id }, senderFrame: rig.landscape.mainFrame }, { type: 'ws-close', clientSocketId: 'l1' });
    await rig.clock.advance(DEADLINE_MS);
    expect(rig.landscape.upstreamSends()).toHaveLength(0);
    expect(rig.divergences).toEqual([]);
  });
});

describe('WsLeaderFrameGate', () => {
  const replication = (followerPolicy: FollowerDeadlinePolicy) => ({
    role: REPLICATION_ROLE.follower,
    followerPolicy,
    followerDeadlineMs: DEADLINE_MS,
  });

  test('channels are matched independently and released on demand', async () => {
    const clock = new ManualClock();
    const gate = new WsLeaderFrameGate(clock);
    gate.recordLeaderFrame('ch-1', 'k', replication(FOLLOWER_POLICY.failClosed));
    const other = gate.decideFollowerFrame('ch-2', 'k', replication(FOLLOWER_POLICY.failClosed));
    expect(await gate.decideFollowerFrame('ch-1', 'k', replication(FOLLOWER_POLICY.failClosed))).toMatchObject({ verdict: WS_FRAME_VERDICT.satisfied });
    gate.releaseChannel('ch-2');
    expect(await other).toMatchObject({ verdict: WS_FRAME_VERDICT.drop });
    expect(gate.trackedChannelCount()).toBe(1);
  });
});

describe('FollowerOpenParking', () => {
  const target = { tabId: 't', wcId: 1, channelKey: 'k', clusterKey: 'c' };

  test('a resume that parks again keeps the original deadline', async () => {
    const clock = new ManualClock();
    const parking = new FollowerOpenParking(clock);
    let deadlines = 0;
    const park = () => parking.park('s', target, DEADLINE_MS, park, () => { deadlines += 1; });
    park();
    await clock.advance(5000);
    parking.resumeFor('t', 'other', 'c');
    await clock.advance(DEADLINE_MS - 5000);
    expect(deadlines).toBe(1);
  });

  test('allow-once flags and wait starts are dropped with their viewport', () => {
    const clock = new ManualClock();
    const parking = new FollowerOpenParking(clock);
    parking.allowWithoutLeaderOnce('a', target);
    parking.park('b', target, DEADLINE_MS, () => undefined, () => undefined);
    parking.drop((t) => t.wcId === 1);
    expect(parking.trackedCount()).toBe(0);
    expect(clock.pendingCount()).toBe(0);
    expect(parking.consumeAllowedWithoutLeader('a')).toBe(false);
  });
});
