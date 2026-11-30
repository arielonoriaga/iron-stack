import { describe, expect, test } from 'bun:test';
import { EventEmitter } from 'node:events';
import {
  DebuggerCoordinator,
  type DebuggerLike,
  type DebuggerTarget,
  CHILD_SESSION_VERDICT,
} from '../src/main/debugger-coordinator';
import { EffectLedger } from '../src/main/effect-ledger';
import { RequestDedupMiddleware, type DedupViewportContext } from '../src/main/request-dedup';
import { ControlSocketServer } from '../src/main/ctl-socket';
import {
  EffectLedgerStore,
  MAX_CANONICAL_KEY_CHARS,
  duplicateUpstreamCount,
  httpEffectCanonicalKey,
  httpEffectKeyFromDedupIdentity,
  opaqueEffectKeyId,
  isUpstreamHttpEffect,
  summarizeEffects,
  toEffectTargetType,
  wsFrameCanonicalKey,
  type EffectObservation,
} from '../src/shared/effect-ledger-core';
import { normalizeRequestForDedup } from '../src/shared/request-dedup-core';

interface SentCommand {
  method: string;
  params?: Record<string, unknown>;
  sessionId?: string;
}

class SessionAwareDebugger extends EventEmitter implements DebuggerLike {
  attached = false;
  commands: SentCommand[] = [];
  failingMethods = new Set<string>();
  responder?: (method: string, params?: Record<string, unknown>, sessionId?: string) => unknown;
  isAttached(): boolean {
    return this.attached;
  }
  attach(): void {
    this.attached = true;
  }
  detach(): void {
    this.attached = false;
  }
  async sendCommand(method: string, params?: Record<string, unknown>, sessionId?: string): Promise<unknown> {
    this.commands.push({ method, params, ...(sessionId !== undefined ? { sessionId } : {}) });
    if (this.failingMethods.has(method)) throw new Error(`${method} failed`);
    return this.responder?.(method, params, sessionId) ?? {};
  }
}

let nextWcId = 9000;
class LedgerFakeWebContents extends EventEmitter implements DebuggerTarget {
  readonly id = nextWcId++;
  readonly debugger = new SessionAwareDebugger();
  destroyed = false;
  isDestroyed(): boolean {
    return this.destroyed;
  }
  cdp(method: string, params: Record<string, unknown>, sessionId = ''): void {
    this.debugger.emit('message', {}, method, params, sessionId);
  }
}

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}

function observation(over: Partial<EffectObservation> = {}): EffectObservation {
  return {
    tabId: 'tab-1',
    pane: 'landscape',
    targetType: 'page',
    kind: 'http',
    method: 'POST',
    url: 'https://app.example.com/api/spin',
    resourceType: 'Fetch',
    canonicalKey: 'k1',
    gestureSeq: null,
    tsMs: 1,
    ...over,
  };
}

describe('effect-ledger-core', () => {
  test('counts non-safe methods, pings and document POSTs as upstream effects, never plain GET/HEAD/OPTIONS', () => {
    for (const method of ['GET', 'head', 'OPTIONS']) {
      expect(isUpstreamHttpEffect(method, 'Fetch')).toBe(false);
    }
    for (const method of ['POST', 'put', 'PATCH', 'DELETE']) {
      expect(isUpstreamHttpEffect(method, 'XHR')).toBe(true);
    }
    expect(isUpstreamHttpEffect('GET', 'Ping')).toBe(true);
    expect(isUpstreamHttpEffect('POST', 'Document')).toBe(true);
    expect(isUpstreamHttpEffect('GET', 'Document')).toBe(false);
  });

  test('maps CDP target types and folds unknown ones into other', () => {
    expect(toEffectTargetType('iframe')).toBe('iframe');
    expect(toEffectTargetType('service_worker')).toBe('service_worker');
    expect(toEffectTargetType('shared_worker')).toBe('shared_worker');
    expect(toEffectTargetType('worklet')).toBe('other');
    expect(toEffectTargetType(undefined)).toBe('other');
  });

  test('HTTP canonical key reuses the dedup identity and falls back to method + origin/path when ineligible', () => {
    const input = {
      method: 'POST',
      url: 'https://app.example.com/api/spin?b=2&a=1',
      resourceType: 'Fetch',
      postData: '{"b":2,"a":1}',
      hasPostData: true,
      requestHeaders: { 'Content-Type': 'application/json' },
    };
    expect(httpEffectCanonicalKey(input)).toBe(`http:${normalizeRequestForDedup(input).key}`);
    expect(httpEffectCanonicalKey({ ...input, url: 'https://app.example.com/api/spin?a=1&b=2', postData: '{"a":1,"b":2}' })).toBe(
      httpEffectCanonicalKey(input),
    );
    expect(httpEffectCanonicalKey({ method: 'get', url: 'https://app.example.com/px?x=1', resourceType: 'Ping' })).toBe(
      'raw:GET https://app.example.com/px',
    );
    const huge = httpEffectCanonicalKey({ ...input, postData: JSON.stringify({ blob: 'x'.repeat(10_000) }) });
    expect(huge.length).toBeLessThanOrEqual(MAX_CANONICAL_KEY_CHARS);
    expect(huge).toContain('sha256:');
  });

  test('WS frame key canonicalizes JSON payload order and separates sockets by origin+path', () => {
    const a = wsFrameCanonicalKey('ws://127.0.0.1:9/sock?t=1', '{"op":"bet","amt":1}');
    const b = wsFrameCanonicalKey('ws://127.0.0.1:9/sock?t=2', '{"amt":1,"op":"bet"}');
    expect(a).toBe(b);
    expect(wsFrameCanonicalKey('ws://127.0.0.1:9/other', '{"amt":1,"op":"bet"}')).not.toBe(a);
  });

  test('ordinal counts occurrences per tab+pane+key', () => {
    const store = new EffectLedgerStore();
    expect(store.record(observation()).ordinal).toBe(1);
    expect(store.record(observation()).ordinal).toBe(2);
    expect(store.record(observation({ pane: 'portrait' })).ordinal).toBe(1);
    expect(store.record(observation({ tabId: 'tab-2' })).ordinal).toBe(1);
    expect(store.record(observation({ canonicalKey: 'k2' })).ordinal).toBe(1);
  });

  test('caps entries per tab, drops oldest and counts drops', () => {
    const store = new EffectLedgerStore(3);
    for (let i = 1; i <= 5; i += 1) store.record(observation({ tsMs: i }));
    const snap = store.snapshot('tab-1');
    expect(snap.entries.map((e) => e.tsMs)).toEqual([3, 4, 5]);
    expect(snap.dropped).toBe(2);
    store.resetTab('tab-1');
    expect(store.snapshot('tab-1')).toEqual({ tabId: 'tab-1', entries: [], dropped: 0 });
  });

  test('dedup satisfaction applies whether it arrives after or before the request is recorded', () => {
    const store = new EffectLedgerStore();
    const recorded = store.record(observation({ requestRef: '7::r1' }));
    expect(recorded.satisfiedByDedup).toBe(false);
    expect(store.markSatisfied('7::r1')).toBe(true);
    expect(store.markSatisfied('7::r2')).toBe(false);
    store.record(observation({ requestRef: '7::r2' }));
    expect(store.snapshot('tab-1').entries.map((e) => e.satisfiedByDedup)).toEqual([true, true]);
    expect(Object.isFrozen(recorded)).toBe(true);
    expect(recorded.satisfiedByDedup).toBe(false);
  });

  test('summary: duplicateUpstream = L + P - max(L, P), dedup-satisfied excluded from upstream, per targetType breakdown', () => {
    expect(duplicateUpstreamCount(2, 1)).toBe(1);
    expect(duplicateUpstreamCount(3, 0)).toBe(0);
    expect(duplicateUpstreamCount(2, 2)).toBe(2);

    const store = new EffectLedgerStore();
    store.record(observation({ pane: 'landscape' }));
    store.record(observation({ pane: 'landscape' }));
    store.record(observation({ pane: 'portrait' }));
    store.record(observation({ pane: 'portrait', requestRef: 'x' }));
    store.markSatisfied('x');
    store.record(observation({ pane: 'landscape', targetType: 'iframe', canonicalKey: 'k-iframe' }));
    store.record(observation({ pane: 'portrait', targetType: 'iframe', canonicalKey: 'k-iframe' }));
    store.record(observation({ pane: 'portrait', targetType: 'worker', canonicalKey: 'k-worker' }));

    const summary = summarizeEffects(store.snapshot('tab-1'));
    const k1 = summary.keys.find((k) => k.keyId === opaqueEffectKeyId({ method: 'POST', url: 'https://app.example.com/api/spin', canonicalKey: 'k1' }))!;
    expect(k1).toMatchObject({ landscapeUpstream: 2, portraitUpstream: 1, satisfiedByDedup: 1, blockedByPolicy: 0, duplicateUpstream: 1 });
    expect(summary.totals).toEqual({
      landscapeUpstream: 3,
      portraitUpstream: 3,
      sharedUpstream: 0,
      satisfiedByDedup: 1,
      blockedByPolicy: 0,
      duplicateUpstream: 2,
      endpointDuplicates: 2,
      entries: 7,
      distinctKeys: 3,
      dropped: 0,
    });
    expect(summary.byTargetType).toEqual({
      page: { landscapeUpstream: 2, portraitUpstream: 1, sharedUpstream: 0, satisfiedByDedup: 1, blockedByPolicy: 0, duplicateUpstream: 1 },
      iframe: { landscapeUpstream: 1, portraitUpstream: 1, sharedUpstream: 0, satisfiedByDedup: 0, blockedByPolicy: 0, duplicateUpstream: 1 },
      worker: { landscapeUpstream: 0, portraitUpstream: 1, sharedUpstream: 0, satisfiedByDedup: 0, blockedByPolicy: 0, duplicateUpstream: 0 },
    });
    expect(summarizeEffects(store.snapshot('tab-1'), 1).keys).toHaveLength(1);
  });

  test('endpointDuplicates catches a mirrored gesture whose bodies differ (r3a x_nonce shape) that duplicateUpstream misses', () => {
    const store = new EffectLedgerStore();
    const url = 'http://127.0.0.1:8080/api/r3a';
    store.record(observation({ url, pane: 'landscape', gestureSeq: 7, canonicalKey: 'http:POST /api/r3a {"x_nonce":"a1"}' }));
    store.record(observation({ url, pane: 'portrait', gestureSeq: 7, canonicalKey: 'http:POST /api/r3a {"x_nonce":"b2"}' }));
    const summary = summarizeEffects(store.snapshot('tab-1'));
    expect(summary.totals.duplicateUpstream).toBe(0);
    expect(summary.endpoints).toEqual([
      { endpoint: `POST ${url}`, landscapeUpstream: 1, portraitUpstream: 1, sharedUpstream: 0, endpointDuplicates: 1 },
    ]);
    expect(summary.totals.endpointDuplicates).toBe(1);
  });

  test('endpointDuplicates pairs panes per gesture, never across gestures; ungestured entries pair only by canonical key', () => {
    const store = new EffectLedgerStore();
    const url = 'http://127.0.0.1:8080/api/x';
    store.record(observation({ url, pane: 'landscape', gestureSeq: 1, canonicalKey: 'a' }));
    store.record(observation({ url, pane: 'portrait', gestureSeq: 2, canonicalKey: 'b' }));
    const tick = url + '/tick';
    const leaderPerTick = ['landscape', 'portrait', 'landscape', 'portrait', 'portrait'] as const;
    leaderPerTick.forEach((pane, i) => store.record(observation({ url: tick, pane, canonicalKey: `t${i}` })));
    store.record(observation({ url: tick, pane: 'landscape', canonicalKey: 'same' }));
    store.record(observation({ url: tick, pane: 'portrait', canonicalKey: 'same' }));
    const byEndpoint = Object.fromEntries(summarizeEffects(store.snapshot('tab-1')).endpoints.map((e) => [e.endpoint, e.endpointDuplicates]));
    expect(byEndpoint).toEqual({ [`POST ${url}`]: 0, [`POST ${tick}`]: 1 });
  });

  test('shared-target effects count as sharedUpstream; a second one in the same gesture is an endpoint duplicate (r6b shape)', () => {
    const store = new EffectLedgerStore();
    const url = 'http://127.0.0.1:8080/api/r6b';
    store.record(observation({ url, pane: 'shared', targetType: 'service_worker', gestureSeq: 3, canonicalKey: 'sw' }));
    store.record(observation({ url, pane: 'shared', targetType: 'service_worker', gestureSeq: 3, canonicalKey: 'sw' }));
    store.record(observation({ url: url + '/boot', pane: 'shared', targetType: 'service_worker', canonicalKey: 'boot' }));
    const summary = summarizeEffects(store.snapshot('tab-1'));
    expect(summary.totals).toMatchObject({ landscapeUpstream: 0, portraitUpstream: 0, sharedUpstream: 3, duplicateUpstream: 0, endpointDuplicates: 1 });
    expect(summary.byTargetType.service_worker).toMatchObject({ sharedUpstream: 3 });
  });
});

describe('DebuggerCoordinator child sessions', () => {
  test('routes child-session messages only to onChildSessionMessage and forwards sessionId on commands', async () => {
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    const root: string[] = [];
    const child: Array<[string, string]> = [];
    coordinator.registerParticipant(wc, 'legacy', { onMessage: (m) => root.push(m) });
    coordinator.registerParticipant(wc, 'child-aware', {
      onMessage: (m) => root.push(`aware:${m}`),
      onChildSessionMessage: (m, _p, sessionId) => child.push([m, sessionId]),
    });
    wc.cdp('Network.requestWillBeSent', {}, '');
    wc.cdp('Network.requestWillBeSent', {}, 'S-child');
    expect(root).toEqual(['Network.requestWillBeSent', 'aware:Network.requestWillBeSent']);
    expect(child).toEqual([['Network.requestWillBeSent', 'S-child']]);

    await coordinator.sendCommand(wc, 'Network.enable', { a: 1 }, 'S-child');
    await coordinator.sendCommand(wc, 'Page.enable');
    expect(wc.debugger.commands).toEqual([
      { method: 'Network.enable', params: { a: 1 }, sessionId: 'S-child' },
      { method: 'Page.enable', params: undefined },
    ]);
  });
});

function setupLedger() {
  const coordinator = new DebuggerCoordinator();
  const landscape = new LedgerFakeWebContents();
  const portrait = new LedgerFakeWebContents();
  const panes = new Map([
    [landscape.id, { tabId: 'tab-1', pane: 'landscape' as const }],
    [portrait.id, { tabId: 'tab-1', pane: 'portrait' as const }],
  ]);
  const bus = new EventEmitter();
  let nowMs = 10_000;
  const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, {
    resolveViewport: (wcId) => panes.get(wcId) ?? null,
    gestures: {
      subscribe: (listener) => {
        bus.on('ev', listener);
        return () => bus.off('ev', listener);
      },
    },
    now: () => nowMs,
  });
  return {
    ledger,
    landscape,
    portrait,
    gesture: (seq: number) => bus.emit('ev', { tabId: 'tab-1', domain: 'gesture', gestureSeq: seq, tsMs: nowMs }),
    advance: (ms: number) => {
      nowMs += ms;
    },
  };
}

function post(wc: LedgerFakeWebContents, requestId: string, sessionId = '', over: Record<string, unknown> = {}) {
  wc.cdp(
    'Network.requestWillBeSent',
    {
      requestId,
      type: 'Fetch',
      request: {
        method: 'POST',
        url: 'http://127.0.0.1:8080/api/spin',
        headers: { 'Content-Type': 'application/json' },
        postData: '{"spin":1}',
        hasPostData: true,
        ...over,
      },
    },
    sessionId,
  );
}

describe('EffectLedger (main, via DebuggerCoordinator)', () => {
  test('an inactive viewport it never ledgered costs no CDP command', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, false);
    expect(landscape.debugger.commands).toEqual([]);
    expect(landscape.debugger.attached).toBe(false);
  });

  test('enables Network + pausing flattened auto-attach on the root and on every child session', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    expect(landscape.debugger.commands.map((c) => [c.method, c.sessionId])).toEqual([
      ['Network.enable', undefined],
      ['Target.setAutoAttach', undefined],
    ]);
    expect(landscape.debugger.commands[1]!.params).toEqual({
      autoAttach: true,
      waitForDebuggerOnStart: true,
      flatten: true,
    });
    expect(landscape.debugger.commands[0]!.params).toEqual({
      maxTotalBufferSize: 1,
      maxResourceBufferSize: 1,
      maxPostDataSize: 256 * 1024,
    });

    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-if', targetInfo: { type: 'iframe' }, waitingForDebugger: false });
    landscape.cdp(
      'Target.attachedToTarget',
      { sessionId: 'S-w', targetInfo: { type: 'worker' }, waitingForDebugger: true },
      'S-if',
    );
    await settle();
    const workerCmds = landscape.debugger.commands.filter((c) => c.sessionId === 'S-w').map((c) => c.method);
    expect(workerCmds).toEqual(['Network.enable', 'Target.setAutoAttach', 'Runtime.runIfWaitingForDebugger']);
    expect(landscape.debugger.commands.filter((c) => c.sessionId === 'S-if').map((c) => c.method)).toEqual([
      'Network.enable',
      'Target.setAutoAttach',
    ]);
    expect(ledger.query('tab-1').observedTargetTypes).toEqual(['iframe', 'page', 'worker']);
  });

  test('records upstream effects per pane and target type, ignoring GETs, with gesture attribution and dedup satisfaction', async () => {
    const { ledger, landscape, portrait, gesture, advance } = setupLedger();
    await ledger.syncViewport(landscape, true);
    await ledger.syncViewport(portrait, true);
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-if', targetInfo: { type: 'iframe' } });
    portrait.cdp('Target.attachedToTarget', { sessionId: 'S-if2', targetInfo: { type: 'iframe' } });

    gesture(42);
    post(landscape, 'L1');
    post(portrait, 'P1');
    ledger.markSatisfiedByDedup(portrait.id, 'P1');
    post(landscape, 'L-get', '', { method: 'GET', postData: undefined, hasPostData: false });
    post(landscape, 'IF1', 'S-if', { url: 'http://127.0.0.1:8081/api/frame-load' });
    post(portrait, 'IF2', 'S-if2', { url: 'http://127.0.0.1:8081/api/frame-load' });
    advance(5000);
    landscape.cdp('Network.webSocketCreated', { requestId: 'ws1', url: 'ws://127.0.0.1:8080/sock' });
    landscape.cdp('Network.webSocketFrameSent', { requestId: 'ws1', response: { opcode: 1, payloadData: '{"b":2,"a":1}' } });
    await settle();

    const result = ledger.query('tab-1');
    expect(result.entries.map((e) => [e.pane, e.targetType, e.kind, e.url, e.satisfiedByDedup, e.gestureSeq, e.ordinal])).toEqual([
      ['landscape', 'page', 'http', 'http://127.0.0.1:8080/api/spin', false, 42, 1],
      ['portrait', 'page', 'http', 'http://127.0.0.1:8080/api/spin', true, 42, 1],
      ['landscape', 'iframe', 'http', 'http://127.0.0.1:8081/api/frame-load', false, 42, 1],
      ['portrait', 'iframe', 'http', 'http://127.0.0.1:8081/api/frame-load', false, 42, 1],
      ['landscape', 'page', 'ws_frame', 'ws://127.0.0.1:8080/sock', false, null, 1],
    ]);
    expect(result.entries[4]!.keyId).toBe(
      opaqueEffectKeyId({ method: 'WS', url: 'ws://127.0.0.1:8080/sock', canonicalKey: wsFrameCanonicalKey('ws://127.0.0.1:8080/sock', '{"a":1,"b":2}') }),
    );
    expect(result.summary.totals).toMatchObject({ landscapeUpstream: 3, portraitUpstream: 1, satisfiedByDedup: 1, blockedByPolicy: 0, duplicateUpstream: 1 });
    expect(result.summary.byTargetType.iframe).toEqual({
      landscapeUpstream: 1,
      portraitUpstream: 1,
      sharedUpstream: 0,
      satisfiedByDedup: 0,
      blockedByPolicy: 0,
      duplicateUpstream: 1,
    });
  });

  test('a paused child target is always resumed: after Network.enable, when it fails, when shared, and while disabling', async () => {
    const { ledger, landscape, portrait } = setupLedger();
    await ledger.syncViewport(landscape, true);
    await ledger.syncViewport(portrait, true);
    landscape.debugger.failingMethods.add('Network.enable');
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-fail', targetInfo: { type: 'worker', targetId: 'T-1' }, waitingForDebugger: true });
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-sw', targetInfo: { type: 'service_worker', targetId: 'T-sw' }, waitingForDebugger: true });
    portrait.cdp('Target.attachedToTarget', { sessionId: 'S-sw-dup', targetInfo: { type: 'service_worker', targetId: 'T-sw' }, waitingForDebugger: true });
    await settle();
    expect(landscape.debugger.commands.filter((c) => c.sessionId === 'S-fail').map((c) => c.method)).toEqual([
      'Network.enable',
      'Target.setAutoAttach',
      'Runtime.runIfWaitingForDebugger',
    ]);
    expect(ledger.query('tab-1').commandFailures).toEqual({ 'Network.enable': 2 });
    expect(portrait.debugger.commands.filter((c) => c.sessionId === 'S-sw-dup').map((c) => c.method)).toEqual([
      'Runtime.runIfWaitingForDebugger',
    ]);

    const disabling = ledger.syncViewport(portrait, false);
    portrait.cdp('Target.attachedToTarget', { sessionId: 'S-late', targetInfo: { type: 'iframe', targetId: 'T-2' }, waitingForDebugger: true });
    await disabling;
    await settle();
    expect(portrait.debugger.commands.filter((c) => c.sessionId === 'S-late').map((c) => c.method).at(-1)).toBe(
      'Runtime.runIfWaitingForDebugger',
    );
  });

  test('takes the body from requestWillBeSent and keys the request exactly as request-dedup identifies it', async () => {
    const coordinator = new DebuggerCoordinator();
    const landscape = new LedgerFakeWebContents();
    const portrait = new LedgerFakeWebContents();
    for (const wc of [landscape, portrait]) {
      wc.debugger.responder = (method) => {
        if (method === 'Page.getFrameTree') return { frameTree: { frame: { id: 'main' } } };
        if (method === 'Fetch.getResponseBody') return { body: '{"ok":true}', base64Encoded: false };
        return {};
      };
    }
    const panes = new Map([
      [landscape.id, { tabId: 'tab-1', pane: 'landscape' as const }],
      [portrait.id, { tabId: 'tab-1', pane: 'portrait' as const }],
    ]);
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, { resolveViewport: (id) => panes.get(id) ?? null });
    const ctx = (paired: LedgerFakeWebContents): DedupViewportContext<LedgerFakeWebContents> => ({
      tabId: 'tab-1',
      active: true,
      pairedWc: paired,
      getOrigin: () => 'http://127.0.0.1:8080',
      getMainFrameId: () => 'main',
    });
    const contexts = new Map([
      [landscape.id, ctx(portrait)],
      [portrait.id, ctx(landscape)],
    ]);
    const dedupKeys: string[] = [];
    const dedup = new RequestDedupMiddleware<LedgerFakeWebContents>(coordinator, {
      resolveViewportContext: (id) => contexts.get(id) ?? null,
      onReplayFulfilled: (wcId, networkId, key) => {
        dedupKeys.push(key);
        ledger.markSatisfiedByDedup(wcId, networkId, key);
      },
      onViewportActivation: (wc, enabled) => void ledger.syncViewport(wc, enabled),
    });
    await dedup.setViewportEnabled(landscape, true);
    await dedup.setViewportEnabled(portrait, true);
    await settle();

    const request = {
      method: 'POST',
      url: 'http://127.0.0.1:8080/api/click?_=123&b=2&a=1',
      headers: { 'Content-Type': 'application/json' },
      postData: '{"spin":1,"nonce":"abc"}',
      hasPostData: true,
    };
    const send = (wc: LedgerFakeWebContents, id: string) => {
      wc.cdp('Network.requestWillBeSent', { requestId: id, type: 'Fetch', frameId: 'main', request });
      wc.cdp('Fetch.requestPaused', { requestId: `f-${id}`, networkId: id, frameId: 'main', resourceType: 'Fetch', request });
    };
    send(landscape, 'L1');
    await settle();
    landscape.cdp('Fetch.requestPaused', {
      requestId: 'f-L1',
      networkId: 'L1',
      responseStatusCode: 200,
      responseHeaders: [{ name: 'Content-Type', value: 'application/json' }],
    });
    await settle();
    send(portrait, 'P1');
    await settle();

    expect(dedupKeys).toHaveLength(1);
    const result = ledger.query('tab-1');
    expect(result.entries.map((e) => [e.pane, e.satisfiedByDedup])).toEqual([
      ['landscape', false],
      ['portrait', true],
    ]);
    const expectedKeyId = opaqueEffectKeyId({
      method: 'POST',
      url: 'http://127.0.0.1:8080/api/click',
      canonicalKey: httpEffectKeyFromDedupIdentity(dedupKeys[0]!),
    });
    expect(result.entries.every((e) => e.keyId === expectedKeyId)).toBe(true);
    expect(result.dedupKeyMismatches).toBe(0);
    dedup.dispose();
  });

  test('disabling stops recording and turns auto-attach off; disposing a viewport clears its tab; reset clears explicitly', async () => {
    const { ledger, landscape, portrait } = setupLedger();
    await ledger.syncViewport(landscape, true);
    await ledger.syncViewport(portrait, true);
    post(landscape, 'L1');
    await settle();
    await ledger.syncViewport(landscape, false);
    expect(landscape.debugger.commands.at(-1)).toMatchObject({
      method: 'Target.setAutoAttach',
      params: { autoAttach: false },
    });
    post(landscape, 'L2');
    await settle();
    expect(ledger.query('tab-1').entries).toHaveLength(1);

    ledger.resetTab('tab-1');
    expect(ledger.query('tab-1').entries).toHaveLength(0);

    post(portrait, 'P1');
    await settle();
    expect(ledger.query('tab-1').entries).toHaveLength(1);
    ledger.disposeWebContents(portrait.id);
    expect(ledger.query('tab-1').entries).toHaveLength(0);
    post(portrait, 'P2');
    await settle();
    expect(ledger.query('tab-1').entries).toHaveLength(0);
  });

  test('a shared target is ledgered once per tab with pane "shared", and handed over when its ledgering session detaches', async () => {
    const { ledger, landscape, portrait } = setupLedger();
    await ledger.syncViewport(landscape, true);
    await ledger.syncViewport(portrait, true);
    const sw = { type: 'service_worker', targetId: 'T-sw' };
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-l', targetInfo: sw });
    portrait.cdp('Target.attachedToTarget', { sessionId: 'S-p', targetInfo: sw });
    await settle();
    expect(portrait.debugger.commands.some((c) => c.sessionId === 'S-p')).toBe(false);
    post(landscape, 'SW-1', 'S-l');
    post(portrait, 'SW-1', 'S-p');
    await settle();
    expect(ledger.query('tab-1').entries.map((e) => [e.pane, e.targetType])).toEqual([['shared', 'service_worker']]);
    expect(ledger.query('tab-1').summary.totals).toMatchObject({ landscapeUpstream: 0, portraitUpstream: 0, sharedUpstream: 1 });

    landscape.cdp('Target.detachedFromTarget', { sessionId: 'S-l' });
    await settle();
    expect(portrait.debugger.commands.some((c) => c.method === 'Network.enable' && c.sessionId === 'S-p')).toBe(true);
    post(portrait, 'SW-2', 'S-p');
    await settle();
    expect(ledger.query('tab-1').entries.map((e) => e.pane)).toEqual(['shared', 'shared']);
  });

  test('a service worker attached by viewports of two tabs is recorded in both tabs, not only in the tab that attached first', async () => {
    const coordinator = new DebuggerCoordinator();
    const other = new LedgerFakeWebContents();
    const mine = new LedgerFakeWebContents();
    const panes = new Map([
      [other.id, { tabId: 'tab-other', pane: 'landscape' as const }],
      [mine.id, { tabId: 'tab-mine', pane: 'portrait' as const }],
    ]);
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, { resolveViewport: (id) => panes.get(id) ?? null });
    await ledger.syncViewport(other, true);
    await ledger.syncViewport(mine, true);
    const sw = { type: 'service_worker', targetId: 'T-sw' };
    other.cdp('Target.attachedToTarget', { sessionId: 'S-o', targetInfo: sw });
    mine.cdp('Target.attachedToTarget', { sessionId: 'S-m', targetInfo: sw });
    await settle();
    post(other, 'SW-1', 'S-o');
    await settle();
    expect(ledger.query('tab-mine').entries.map((e) => [e.pane, e.targetType])).toEqual([['shared', 'service_worker']]);
    expect(ledger.query('tab-other').entries.map((e) => e.pane)).toEqual(['shared']);
  });

  test('dedup satisfaction matches a request recorded on a child session (worker fetch intercepted by the page)', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-w', targetInfo: { type: 'worker', targetId: 'T-w' } });
    post(landscape, 'W-1', 'S-w');
    await settle();
    ledger.markSatisfiedByDedup(landscape.id, 'W-1');
    expect(ledger.query('tab-1').entries.map((e) => [e.targetType, e.satisfiedByDedup])).toEqual([['worker', true]]);
  });

  test('reports command failures per CDP method instead of swallowing them', async () => {
    const { ledger, landscape } = setupLedger();
    const original = landscape.debugger.sendCommand.bind(landscape.debugger);
    landscape.debugger.sendCommand = async (method, params, sessionId) => {
      if (method === 'Target.setAutoAttach' && sessionId) throw new Error("'Target.setAutoAttach' wasn't found");
      return original(method, params, sessionId);
    };
    await ledger.syncViewport(landscape, true);
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-w', targetInfo: { type: 'worker', targetId: 'T-w' } });
    await settle();
    expect(ledger.query('tab-1').commandFailures).toEqual({ 'Target.setAutoAttach': 1 });
  });

  test('bounds the raw entry window by limit', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    for (let i = 0; i < 8; i += 1) post(landscape, `L${i}`);
    await settle();
    expect(ledger.query('tab-1', 3).entries).toHaveLength(3);
    expect(ledger.query('tab-1', 3).summary.totals.entries).toBe(8);
    expect(ledger.query('tab-1', 10_000).entries).toHaveLength(8);
  });
});

const SECRETS = ['SEKRET123', 'OAUTHCODE', 'hunter2', 'TOKEN-XYZ', 'WSQSECRET'];

function recordSecretBearingEffects(wc: LedgerFakeWebContents): void {
  wc.cdp('Network.requestWillBeSent', {
    requestId: 'S1',
    type: 'Fetch',
    request: {
      method: 'POST',
      url: 'https://x.test/login?api_key=SEKRET123&code=OAUTHCODE',
      headers: { 'Content-Type': 'application/json' },
      postData: '{"password":"hunter2"}',
      hasPostData: true,
    },
  });
  wc.cdp('Network.webSocketCreated', { requestId: 'ws1', url: 'wss://x.test/ws?token=WSQSECRET' });
  wc.cdp('Network.webSocketFrameSent', { requestId: 'ws1', response: { opcode: 1, payloadData: '{"auth":"Bearer TOKEN-XYZ"}' } });
}

describe('EffectLedger privacy, bounds and liveness', () => {
  test('a secret in query, body or WS payload never appears in the serialized result; keys stay distinct by an opaque id', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    recordSecretBearingEffects(landscape);
    await settle();
    const serialized = JSON.stringify(ledger.query('tab-1'));
    for (const secret of SECRETS) expect(serialized).not.toContain(secret);
    const result = ledger.query('tab-1');
    expect(result.entries.map((e) => e.keyId)).toEqual([
      expect.stringMatching(/^POST https:\/\/x\.test\/login#[0-9a-f]{12}$/),
      expect.stringMatching(/^WS wss:\/\/x\.test\/ws#[0-9a-f]{12}$/),
    ]);
    expect(result.summary.keys).toHaveLength(2);
  });

  test('a page request answered by a service worker is not an upstream effect (the SW session records its own fetch)', async () => {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    post(landscape, 'P-sw');
    landscape.cdp('Network.responseReceived', { requestId: 'P-sw', response: { fromServiceWorker: true } });
    post(landscape, 'P-net');
    landscape.cdp('Network.responseReceived', { requestId: 'P-net', response: { fromServiceWorker: false } });
    await settle();
    expect(ledger.query('tab-1').entries).toHaveLength(1);
  });

  test('a follower request blocked by the leader-mode policy is counted as blockedByPolicy, never as upstream', async () => {
    const { ledger, portrait } = setupLedger();
    await ledger.syncViewport(portrait, true);
    post(portrait, 'P-blocked');
    ledger.markBlockedByPolicy(portrait.id, 'P-blocked');
    ledger.markBlockedByPolicy(portrait.id, 'P-blocked-early');
    post(portrait, 'P-blocked-early');
    post(portrait, 'P-sent');
    await settle();
    const result = ledger.query('tab-1');
    expect(result.entries.map((e) => e.blockedByPolicy)).toEqual([true, true, false]);
    expect(result.summary.totals).toMatchObject({ portraitUpstream: 1, blockedByPolicy: 2, satisfiedByDedup: 0 });
  });

  test('child-session bookkeeping is pruned on detach and on disable', async () => {
    const { ledger, landscape, portrait } = setupLedger();
    await ledger.syncViewport(landscape, true);
    await ledger.syncViewport(portrait, true);
    const sw = { type: 'service_worker', targetId: 'T-sw' };
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-l', targetInfo: sw });
    portrait.cdp('Target.attachedToTarget', { sessionId: 'S-p', targetInfo: sw });
    landscape.cdp('Target.attachedToTarget', { sessionId: 'S-w', targetInfo: { type: 'worker', targetId: 'T-w' } });
    await settle();
    const internals = ledger as unknown as {
      viewports: Map<number, { targetIdBySession: Map<string, string>; targetTypeBySession: Map<string, string> }>;
      declinedTargetTypes: Map<string, string>;
      attachedSessionsByTargetId: Map<string, unknown>;
      sharedTargetOwnerById: Map<string, unknown>;
    };
    portrait.cdp('Target.detachedFromTarget', { sessionId: 'S-p' });
    landscape.cdp('Target.detachedFromTarget', { sessionId: 'S-l' });
    await settle();
    expect(internals.viewports.get(portrait.id)!.targetIdBySession.size).toBe(0);
    expect(internals.viewports.get(landscape.id)!.targetIdBySession.size).toBe(1);
    expect(internals.declinedTargetTypes.size).toBe(0);
    expect(internals.attachedSessionsByTargetId.has('T-sw')).toBe(false);
    expect(internals.sharedTargetOwnerById.has('T-sw')).toBe(false);
    await ledger.syncViewport(landscape, false);
    expect(internals.viewports.get(landscape.id)!.targetIdBySession.size).toBe(0);
    expect(internals.attachedSessionsByTargetId.size).toBe(0);
  });

  test('every participant prepares a paused child before it is resumed, even a child the ledger declines', async () => {
    const FRAME_SESSION = 'S-frame';
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    const prepared: string[] = [];
    coordinator.registerParticipant(wc, 'interceptor', {
      prepareChildSessionWithinOwnDeadline: async (child) => {
        await coordinator.sendCommand(wc, 'Fetch.enable', {}, child.sessionId);
        prepared.push(child.sessionId + ':' + child.targetType + ':' + child.url);
      },
    });
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, {
      resolveViewport: () => ({ tabId: 'tab-1', pane: 'landscape' }),
    });
    await ledger.syncViewport(wc, true);
    wc.cdp('Target.attachedToTarget', {
      sessionId: FRAME_SESSION,
      targetInfo: { type: 'iframe', targetId: 'T-1', url: 'https://games.example.net/f' },
      waitingForDebugger: true,
    });
    await settle();
    expect(prepared).toEqual([FRAME_SESSION + ':iframe:https://games.example.net/f']);
    const childMethods = wc.debugger.commands.filter((c) => c.sessionId === FRAME_SESSION).map((c) => c.method);
    expect(childMethods.indexOf('Fetch.enable')).toBeLessThan(childMethods.indexOf('Runtime.runIfWaitingForDebugger'));
  });

  test('the coordinator maps attached child targets to their sessions and forgets them on detach', async () => {
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    coordinator.registerParticipant(wc, 'observer', {});
    wc.cdp('Target.attachedToTarget', { sessionId: 'S-1', targetInfo: { type: 'iframe', targetId: 'F-1' }, waitingForDebugger: false });
    expect(coordinator.childSessionForTarget(wc, 'F-1')).toBe('S-1');
    wc.cdp('Target.detachedFromTarget', { sessionId: 'S-1' });
    expect(coordinator.childSessionForTarget(wc, 'F-1')).toBeUndefined();
  });

  test('a child a participant keeps paused is not resumed until the ledger is disabled', async () => {
    const HELD_SESSION = 'S-held';
    const RESUME_CHILD = 'Runtime.runIfWaitingForDebugger';
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    coordinator.registerParticipant(wc, 'interceptor', { prepareChildSessionWithinOwnDeadline: () => CHILD_SESSION_VERDICT.keepPaused });
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, { resolveViewport: () => ({ tabId: 'tab-1', pane: 'portrait' }) });
    await ledger.syncViewport(wc, true);
    wc.cdp('Target.attachedToTarget', { sessionId: HELD_SESSION, targetInfo: { type: 'iframe', targetId: 'T-1' }, waitingForDebugger: true });
    await settle();
    const resumes = () => wc.debugger.commands.filter((c) => c.sessionId === HELD_SESSION && c.method === RESUME_CHILD);
    expect(resumes()).toHaveLength(0);
    await ledger.syncViewport(wc, false);
    expect(resumes()).toHaveLength(1);
  });

  test('a child whose Network.enable never settles is still resumed after the prepare budget', async () => {
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    wc.debugger.responder = (method, _params, sessionId) =>
      method === 'Network.enable' && sessionId === 'S-stuck' ? new Promise(() => undefined) : {};
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, {
      resolveViewport: () => ({ tabId: 'tab-1', pane: 'landscape' }),
      childPrepareTimeoutMs: 20,
    });
    await ledger.syncViewport(wc, true);
    wc.cdp('Target.attachedToTarget', { sessionId: 'S-stuck', targetInfo: { type: 'iframe', targetId: 'T-1' }, waitingForDebugger: true });
    await new Promise((resolve) => setTimeout(resolve, 60));
    expect(wc.debugger.commands.filter((c) => c.sessionId === 'S-stuck').map((c) => c.method)).toEqual([
      'Network.enable',
      'Runtime.runIfWaitingForDebugger',
    ]);
  });

  test('disabling retries a failed auto-attach-off once and resumes still-paused children before unsubscribing', async () => {
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    wc.debugger.responder = (method, params, sessionId) => {
      if (method === 'Target.setAutoAttach' && params?.autoAttach === false) throw new Error('off failed');
      if (method === 'Network.enable' && sessionId === 'S-slow') return new Promise(() => undefined);
      return {};
    };
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, {
      resolveViewport: () => ({ tabId: 'tab-1', pane: 'landscape' }),
      childPrepareTimeoutMs: 200,
    });
    await ledger.syncViewport(wc, true);
    wc.cdp('Target.attachedToTarget', { sessionId: 'S-slow', targetInfo: { type: 'worker', targetId: 'T-1' }, waitingForDebugger: true });
    await settle();
    await ledger.syncViewport(wc, false);
    const offAttempts = wc.debugger.commands.filter((c) => c.method === 'Target.setAutoAttach' && c.params?.autoAttach === false);
    expect(offAttempts).toHaveLength(2);
    expect(wc.debugger.commands.filter((c) => c.sessionId === 'S-slow').map((c) => c.method)).toEqual([
      'Network.enable',
      'Runtime.runIfWaitingForDebugger',
    ]);
    await new Promise((resolve) => setTimeout(resolve, 250));
    expect(wc.debugger.commands.filter((c) => c.method === 'Runtime.runIfWaitingForDebugger')).toHaveLength(1);
  });

  test('disposing while an enable is in flight never sends auto-attach after the dispose', async () => {
    const coordinator = new DebuggerCoordinator();
    const wc = new LedgerFakeWebContents();
    let releaseEnable!: () => void;
    wc.debugger.responder = (method, _params, sessionId) =>
      method === 'Network.enable' && !sessionId ? new Promise<void>((resolve) => (releaseEnable = resolve)).then(() => ({})) : {};
    const ledger = new EffectLedger<LedgerFakeWebContents>(coordinator, {
      resolveViewport: () => ({ tabId: 'tab-1', pane: 'landscape' }),
    });
    const enabling = ledger.syncViewport(wc, true);
    await settle();
    ledger.disposeWebContents(wc.id);
    releaseEnable();
    await enabling;
    await settle();
    expect(wc.debugger.commands.some((c) => c.method === 'Target.setAutoAttach')).toBe(false);
  });
});

describe('ctl-socket browser_effects', () => {
  async function rig() {
    const { ledger, landscape } = setupLedger();
    await ledger.syncViewport(landscape, true);
    for (let i = 0; i < 3; i += 1) post(landscape, `L${i}`);
    recordSecretBearingEffects(landscape);
    await settle();
    const tabManager = {
      getActiveTab: () => ({ id: 'tab-1' }),
      getTabSessionMode: (tabId: string) => new Map([['tab-1', 'isolated']]).get(tabId) ?? null,
      effectLedger: ledger,
    };
    const ctl = new ControlSocketServer(tabManager as never, '/tmp/unused-effects-test.sock');
    const dispatch = (params: Record<string, unknown>) =>
      (ctl as unknown as { dispatch: (m: string, p: Record<string, unknown>) => Promise<{ tabId: string; entries: unknown[]; reset: boolean; sessionMode: string | null }> }).dispatch(
        'browser_effects',
        params,
      );
    return { dispatch };
  }

  test('rejects unknown keys and mistyped reset/limit', async () => {
    const { dispatch } = await rig();
    await expect(dispatch({ tab_id: 'tab-1', viewport: 'both' })).rejects.toThrow("unknown property 'viewport'");
    await expect(dispatch({ reset: 'yes' })).rejects.toThrow('reset must be a boolean');
    await expect(dispatch({ limit: '5' })).rejects.toThrow('limit must be a number');
  });

  test('defaults to the active tab, clamps limit to 1..500, resets only after reading, and never serializes secrets', async () => {
    const { dispatch } = await rig();
    const tiny = await dispatch({ limit: 0 });
    expect(tiny.tabId).toBe('tab-1');
    expect(tiny.entries).toHaveLength(1);
    expect((await dispatch({ limit: 100_000 })).entries).toHaveLength(5);
    const read = await dispatch({ reset: true });
    expect(read.entries).toHaveLength(5);
    expect(read.reset).toBe(true);
    expect(read.sessionMode).toBe('isolated');
    for (const secret of SECRETS) expect(JSON.stringify(read)).not.toContain(secret);
    expect((await dispatch({})).entries).toHaveLength(0);
  });
});
