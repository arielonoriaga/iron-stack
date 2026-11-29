import fs from 'node:fs';
import path from 'node:path';
import { launchElectronSession } from '../test/e2e/lib/electron-harness';
import type { ControlSocketClientApi } from '../test/e2e/lib/types';

type Pane = 'portrait' | 'landscape';

interface Scenario {
  id: string;
  row: string;
  title: string;
  expectedHits: number;
  gesture: boolean;
  settleMs: number;
  page: (origins: Origins) => string;
  probePanes?: boolean;
}

interface Origins {
  a: string;
  b: string;
  wsA: string;
}

interface LedgerKey {
  keyId: string;
  kind: string;
  method: string;
  url: string;
  landscapeUpstream: number;
  portraitUpstream: number;
  sharedUpstream?: number;
  satisfiedByDedup: number;
  duplicateUpstream: number;
}

interface LedgerEndpoint {
  endpoint: string;
  endpointDuplicates: number;
}

interface LedgerEntry {
  pane: Pane;
  targetType: string;
  kind: string;
  method: string;
  url: string;
  resourceType: string;
  satisfiedByDedup: boolean;
}

interface EffectsReply {
  summary: { keys: LedgerKey[]; endpoints?: LedgerEndpoint[]; totals: Record<string, number> };
  entries: LedgerEntry[];
  observedTargetTypes: string[];
  ledgeredViewports: number;
  commandFailures: Record<string, number>;
  dedupKeyMismatches: number;
}

interface ScenarioResult {
  id: string;
  row: string;
  title: string;
  expectedHits: number;
  serverHits: number;
  serverHitsByPath: Record<string, number>;
  distinctBodies: number;
  ledger: {
    landscapeUpstream: number;
    portraitUpstream: number;
    sharedUpstream: number;
    upstream: number;
    satisfiedByDedup: number;
    duplicateUpstream: number;
    endpointDuplicates: number;
    byTargetType: Record<string, number>;
    resourceTypes: Record<string, number>;
    ledgeredViewports: number;
    observedTargetTypes: string[];
    commandFailures: Record<string, number>;
    dedupKeyMismatches: number;
  };
  ledgerMatchesServer: boolean;
  panesReady: Record<Pane, boolean>;
  interact: unknown;
  paneProbes: Record<Pane, unknown>;
  error?: string;
}

function parseArgs(argv: string[]) {
  const get = (flag: string) => {
    const i = argv.indexOf(flag);
    return i >= 0 ? argv[i + 1] : undefined;
  };
  const out = get('--out');
  if (!out) {
    throw new Error('usage: bun scripts/replication-baseline.ts --out <dir> [--runs 3] [--only id,id] [--app <app root>]');
  }
  const only = get('--only');
  return {
    out,
    runs: Number(get('--runs') ?? 3),
    only: only ? new Set(only.split(',')) : null,
    appRoot: get('--app'),
  };
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

const FULL_BUTTON_CSS =
  'body{margin:0}#go{position:fixed;inset:0;width:100vw;height:100vh;font-size:24px}' +
  '#f{position:fixed;inset:0;width:100vw;height:100vh;border:0}';

function html(body: string, script = ''): string {
  return '<!doctype html><meta charset=utf-8><style>' + FULL_BUTTON_CSS + '</style>' + body +
    '<script>window.__fired=0;' + script + '</script>';
}

const postJson = (url: string, bodyExpr: string, extra = '') =>
  "fetch('" + url + "',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(" +
  bodyExpr + ')' + extra + '})';

function clickPage(action: string, ready = 'window.__ready=true;'): string {
  return html(
    '<button id=go>go</button>',
    ready + "document.getElementById('go').addEventListener('click',()=>{window.__fired++;" + action + '});',
  );
}

function iframeHost(frameUrl: string, relayButton = ''): string {
  return html(
    relayButton + '<iframe id=f src="' + frameUrl + '"' + (relayButton ? ' style="top:50vh;height:50vh"' : '') + '></iframe>',
    (relayButton ? "document.getElementById('go').addEventListener('click',()=>{window.__fired++;document.getElementById('f').contentWindow.postMessage('go','*');});" : '') +
      "window.__down=0;addEventListener('message',(e)=>{if(e.data==='ready')window.__ready=true;if(e.data==='fired')window.__fired++;if(e.data==='down')window.__down++;});",
  );
}

function framePage(endpoint: string): string {
  return html(
    '<button id=go>go</button>',
    "parent.postMessage('ready','*');addEventListener('pointerdown',()=>parent.postMessage('down','*'));" +
      "addEventListener('message',(e)=>{if(e.data==='go')document.getElementById('go').click();});" +
      "document.getElementById('go').addEventListener('click',()=>{parent.postMessage('fired','*');" +
      postJson(endpoint, '{a:1}') + ';});',
  );
}

const SCENARIOS: Scenario[] = [
  { id: 'c0', row: 'control', title: 'fetch POST on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage(postJson('/api/c0', '{a:1}')) },
  { id: 'r1', row: '1', title: 'cross-site iframe fetch POST on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: (o) => iframeHost(o.b + '/frame/r1') },
  { id: 'r1c', row: '1', title: 'cross-site iframe fetch POST, click in parent relayed by postMessage', expectedHits: 1, gesture: true, settleMs: 3000,
    page: (o) => iframeHost(o.b + '/frame/r1c', '<button id=go style=height:50vh>go</button>') },
  { id: 'r1b', row: '1', title: 'same-site iframe fetch POST on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: (o) => iframeHost(o.a + '/frame/r1b') },
  { id: 'r2', row: '2', title: 'classic form POST submit on click', expectedHits: 1, gesture: true, settleMs: 4000,
    page: () => html('<form method=post action=/api/r2><input type=hidden name=q value=1><button id=go>go</button></form>', 'window.__ready=true;') },
  { id: 'r3a', row: '3', title: 'fetch POST with unfamiliar random field (x_nonce)', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage(postJson('/api/r3a', '{a:1,x_nonce:crypto.randomUUID()}')) },
  { id: 'r3b', row: '3', title: 'fetch POST with viewport-specific field (deviceType)', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage(postJson('/api/r3b', "{a:1,deviceType:matchMedia('(orientation: portrait)').matches?'mobile':'desktop'}")) },
  { id: 'r4', row: '4', title: 'timer POST every 2 s for 10 s (no gesture)', expectedHits: 5, gesture: false, settleMs: 12000,
    page: () => html('<p>heartbeat</p>',
      'window.__ready=true;let beat=0;const t=setInterval(()=>{beat++;window.__fired++;' +
        postJson('/api/r4', '{beat}') + ';if(beat>=5)clearInterval(t);},2000);') },
  { id: 'r5a', row: '5', title: 'navigator.sendBeacon on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage("navigator.sendBeacon('/api/r5a',JSON.stringify({e:'click'}))") },
  { id: 'r5b', row: '5', title: 'fetch keepalive:true POST on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage(postJson('/api/r5b', "{e:'click'}", ',keepalive:true')) },
  { id: 'r6a', row: '6', title: 'dedicated worker fetch POST on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage("window.__w.postMessage('go')",
      "window.__w=new Worker('/worker-r6a.js');window.__w.onmessage=(e)=>{if(e.data==='up')window.__ready=true;};") },
  { id: 'r6b', row: '6', title: 'service-worker fetch POST on message (click)', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage("navigator.serviceWorker.ready.then((r)=>r.active.postMessage('go'))",
      "navigator.serviceWorker.register('/sw-r6b.js').then(()=>navigator.serviceWorker.ready).then(()=>{window.__ready=true;});") },
  { id: 'r7', row: '7', title: 'BroadcastChannel/localStorage guard + IndexedDB outbox flush on click', expectedHits: 1, gesture: true, settleMs: 3000,
    probePanes: true,
    page: () => clickPage(
      "const o=indexedDB.open('r7',1);o.onupgradeneeded=()=>o.result.createObjectStore('outbox',{autoIncrement:true});" +
      "o.onsuccess=()=>{const db=o.result;const tx=db.transaction('outbox','readwrite');tx.objectStore('outbox').add({action:'buy'});" +
      "tx.oncomplete=()=>{const rt=db.transaction('outbox','readwrite');const st=rt.objectStore('outbox');const keys=st.getAllKeys();const vals=st.getAll();" +
      "rt.oncomplete=()=>{keys.result.forEach((k,i)=>{window.__flushed=(window.__flushed||0)+1;" + postJson('/api/r7', '{id:k,item:vals.result[i]}') + ";});" +
      "const dt=db.transaction('outbox','readwrite');keys.result.forEach((k)=>dt.objectStore('outbox').delete(k));};};};",
      "const bc=new BroadcastChannel('r7');bc.onmessage=(e)=>{window.__guardBc=true;if(e.data==='hello')bc.postMessage('here');};bc.postMessage('hello');" +
      "addEventListener('storage',(e)=>{if(e.key==='r7-open')window.__guardLs=true;});localStorage.setItem('r7-open',String(Math.random()));" +
      'window.__ready=true;'),
  },
  { id: 'r8', row: '8', title: 'multipart/form-data with Blob on click', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage("const fd=new FormData();fd.append('note','x');fd.append('file',new Blob(['hello'],{type:'text/plain'}),'a.txt');fetch('/api/r8',{method:'POST',body:fd})") },
  { id: 'r9', row: '6', title: 'page fetch POST intercepted and forwarded by a service worker (respondWith(fetch))', expectedHits: 1, gesture: true, settleMs: 3000,
    page: () => clickPage("fetch('/api/r9',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({a:1})})",
      "navigator.serviceWorker.register('/sw-r9.js',{scope:'/s/r9'}).then(()=>{if(navigator.serviceWorker.controller){window.__ready=true;}else{navigator.serviceWorker.addEventListener('controllerchange',()=>{window.__ready=true;});}});") },
  { id: 'r10', row: 'control', title: 'fetch POST answered by 307 redirect to a second POST hop', expectedHits: 2, gesture: true, settleMs: 3000,
    page: () => clickPage("fetch('/api/r10',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({a:1})})") },
  { id: 'ws', row: 'control', title: 'one outbound WebSocket frame on click (mux)', expectedHits: 1, gesture: true, settleMs: 3000,
    page: (o) => clickPage("window.__ws.send('click-1')",
      "window.__ws=new WebSocket('" + o.wsA + "/ws/ws');window.__ws.onopen=()=>{window.__ready=true;};") },
];

const WORKER_R6A = "onmessage=()=>{" + postJson('/api/r6a', '{a:1}') + "};postMessage('up');";
const SW_R6B = "self.addEventListener('install',()=>self.skipWaiting());self.addEventListener('activate',(e)=>e.waitUntil(self.clients.claim()));" +
  "self.addEventListener('message',(e)=>{e.waitUntil(" + postJson('/api/r6b', '{sw:1}') + ');});';

const SW_R9 = "self.addEventListener('install',()=>self.skipWaiting());self.addEventListener('activate',(e)=>e.waitUntil(self.clients.claim()));" +
  "self.addEventListener('fetch',(e)=>{if(new URL(e.request.url).pathname==='/api/r9')e.respondWith(fetch(e.request));});";
const REDIRECT_FIRST_HOP = '/api/r10';

function redirectFirstHop(url: URL, headers: Record<string, string>): Response | null {
  if (url.pathname !== REDIRECT_FIRST_HOP || url.searchParams.has('hop')) return null;
  return new Response(null, { status: 307, headers: { location: REDIRECT_FIRST_HOP + '?hop=2', ...headers } });
}

class HitCounter {
  private hits = new Map<string, number>();
  private bodies = new Map<string, Set<string>>();

  record(key: string, body: string): void {
    this.hits.set(key, (this.hits.get(key) ?? 0) + 1);
    let set = this.bodies.get(key);
    if (!set) {
      set = new Set();
      this.bodies.set(key, set);
    }
    set.add(body);
  }

  reset(): void {
    this.hits.clear();
    this.bodies.clear();
  }

  forScenario(id: string): { total: number; byPath: Record<string, number>; distinctBodies: number } {
    const byPath: Record<string, number> = {};
    let total = 0;
    let distinctBodies = 0;
    for (const [key, n] of this.hits) {
      const pathname = key.split(' ')[1] ?? '';
      if (pathname !== '/api/' + id && pathname !== '/ws/' + id) continue;
      byPath[key] = n;
      total += n;
      distinctBodies += this.bodies.get(key)?.size ?? 0;
    }
    return { total, byPath, distinctBodies };
  }
}

const SCRIPT_FIXTURES: ReadonlyMap<string, string> = new Map([
  ['/worker-r6a.js', WORKER_R6A],
  ['/sw-r6b.js', SW_R6B],
  ['/sw-r9.js', SW_R9],
]);

function startServers(counter: HitCounter) {
  const pageFor = new Map<string, Scenario>(SCENARIOS.map((s) => [s.id, s]));
  let origins: Origins = { a: '', b: '', wsA: '' };
  const respond = async (req: Request, server: { upgrade: (r: Request, o: { data: { path: string } }) => boolean }) => {
    const url = new URL(req.url);
    const p = url.pathname;
    if (p.startsWith('/ws/') && server.upgrade(req, { data: { path: p } })) return undefined;
    const noStore = { 'cache-control': 'no-store' };
    if (req.method !== 'GET' && req.method !== 'HEAD' && req.method !== 'OPTIONS' && p.startsWith('/api/')) {
      counter.record(req.method + ' ' + p, await req.text());
      const redirect = redirectFirstHop(url, noStore);
      if (redirect) return redirect;
      if (p === '/api/r2') return new Response(html('<p id=done>submitted</p>'), { headers: { 'content-type': 'text/html', ...noStore } });
      return Response.json({ ok: true }, { headers: noStore });
    }
    if (p.startsWith('/s/')) {
      const scenario = pageFor.get(p.slice(3));
      if (scenario) return new Response(scenario.page(origins), { headers: { 'content-type': 'text/html', ...noStore } });
    }
    if (p.startsWith('/frame/')) return new Response(framePage('/api/' + p.slice(7)), { headers: { 'content-type': 'text/html', ...noStore } });
    const script = SCRIPT_FIXTURES.get(p);
    if (script !== undefined) return new Response(script, { headers: { 'content-type': 'text/javascript', ...noStore } });
    if (p === '/idle') return new Response(html('<p>idle</p>'), { headers: { 'content-type': 'text/html', ...noStore } });
    return new Response('not found', { status: 404 });
  };
  const websocket = {
    message(ws: { data: { path: string } }, message: string | Buffer) {
      counter.record('WS ' + ws.data.path, String(message));
    },
  };
  const a = Bun.serve<{ path: string }, never>({ hostname: '127.0.0.1', port: 0, fetch: respond, websocket });
  const b = Bun.serve<{ path: string }, never>({ hostname: '127.0.0.1', port: 0, fetch: respond, websocket });
  origins = { a: 'http://127.0.0.1:' + a.port, b: 'http://localhost:' + b.port, wsA: 'ws://127.0.0.1:' + a.port };
  return { origins, stop: () => { a.stop(true); b.stop(true); } };
}

async function evalPane(ctl: ControlSocketClientApi, tabId: string, pane: Pane, expr: string): Promise<unknown> {
  const res = await ctl.evalJs('JSON.stringify(' + expr + ')', pane, tabId);
  let value: unknown = res.value;
  for (let i = 0; i < 2 && typeof value === 'string'; i += 1) {
    try {
      value = JSON.parse(value);
    } catch {
      break;
    }
  }
  return value;
}

async function waitPanesReady(ctl: ControlSocketClientApi, tabId: string, timeoutMs: number): Promise<Record<Pane, boolean>> {
  const ready: Record<Pane, boolean> = { portrait: false, landscape: false };
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline && !(ready.portrait && ready.landscape)) {
    for (const pane of ['portrait', 'landscape'] as const) {
      if (ready[pane]) continue;
      ready[pane] = await evalPane(ctl, tabId, pane, 'window.__ready===true').then((v) => v === true, () => false);
    }
    if (!(ready.portrait && ready.landscape)) await sleep(150);
  }
  return ready;
}

function isScenarioEffect(url: string, id: string): boolean {
  try {
    const p = new URL(url).pathname;
    return p === '/api/' + id || p === '/ws/' + id;
  } catch {
    return false;
  }
}

function summarizeLedger(reply: EffectsReply, id: string): ScenarioResult['ledger'] {
  const keys = reply.summary.keys.filter((k) => isScenarioEffect(k.url, id));
  const entries = reply.entries.filter((e) => isScenarioEffect(e.url, id));
  const sum = (f: (k: LedgerKey) => number) => keys.reduce((acc, k) => acc + f(k), 0);
  const tally = (f: (e: LedgerEntry) => string) => {
    const out: Record<string, number> = {};
    for (const e of entries) out[f(e)] = (out[f(e)] ?? 0) + 1;
    return out;
  };
  const landscapeUpstream = sum((k) => k.landscapeUpstream);
  const portraitUpstream = sum((k) => k.portraitUpstream);
  const sharedUpstream = sum((k) => k.sharedUpstream ?? 0);
  const endpoints = (reply.summary.endpoints ?? []).filter((e) => isScenarioEffect(e.endpoint.slice(e.endpoint.indexOf(' ') + 1), id));
  return {
    landscapeUpstream,
    portraitUpstream,
    sharedUpstream,
    upstream: landscapeUpstream + portraitUpstream + sharedUpstream,
    satisfiedByDedup: sum((k) => k.satisfiedByDedup),
    duplicateUpstream: sum((k) => k.duplicateUpstream),
    endpointDuplicates: endpoints.reduce((acc, e) => acc + e.endpointDuplicates, 0),
    byTargetType: tally((e) => e.pane + ':' + e.targetType + (e.satisfiedByDedup ? ':dedup' : '')),
    resourceTypes: tally((e) => e.resourceType || 'unknown'),
    ledgeredViewports: reply.ledgeredViewports,
    observedTargetTypes: reply.observedTargetTypes,
    commandFailures: reply.commandFailures,
    dedupKeyMismatches: reply.dedupKeyMismatches,
    sessionDiagnostics: (reply as { sessionDiagnostics?: unknown }).sessionDiagnostics,
  };
}

async function runScenario(ctl: ControlSocketClientApi, counter: HitCounter, origins: Origins, s: Scenario): Promise<ScenarioResult> {
  counter.reset();
  const opened = await ctl.request<{ tab: { id: string } | null }>('browser_open', {
    url: origins.a + '/s/' + s.id,
    mode: 'dual',
    session: 'shared',
  });
  const tabId = opened.tab?.id;
  if (!tabId) throw new Error('browser_open returned no tab for ' + s.id);
  try {
    await ctl.waitForTabReady(tabId, { timeoutMs: 15_000 });
    const panesReady = await waitPanesReady(ctl, tabId, 10_000);
    let interact: unknown = null;
    if (s.gesture) {
      await ctl.request('browser_effects', { tab_id: tabId, reset: true, limit: 1 }).catch(() => undefined);
      counter.reset();
      interact = await ctl.request('browser_interact', {
        tab_id: tabId,
        action: 'click',
        selector: s.id === 'r1' || s.id === 'r1b' ? '#f' : '#go',
        viewport: 'landscape',
        mirror: true,
      });
    }
    await sleep(s.settleMs);
    const reply = await ctl
      .request<EffectsReply>('browser_effects', { tab_id: tabId, limit: 500 })
      .catch((): EffectsReply => ({ summary: { keys: [] }, entries: [] }) as unknown as EffectsReply);
    const server = counter.forScenario(s.id);
    const ledger = summarizeLedger(reply, s.id);
    const paneProbes: Record<Pane, unknown> = { portrait: null, landscape: null };
    if (s.id !== 'r2') {
      for (const pane of ['portrait', 'landscape'] as const) {
        paneProbes[pane] = await evalPane(ctl, tabId, pane,
          '{fired:window.__fired,down:window.__down,guardBc:!!window.__guardBc,guardLs:!!window.__guardLs,flushed:window.__flushed||0}').catch((e) => String(e));
      }
    }
    return {
      id: s.id,
      row: s.row,
      title: s.title,
      expectedHits: s.expectedHits,
      serverHits: server.total,
      serverHitsByPath: server.byPath,
      distinctBodies: server.distinctBodies,
      ledger,
      ledgerMatchesServer: ledger.upstream === server.total,
      panesReady,
      interact,
      paneProbes,
    };
  } finally {
    await ctl.request('browser_close_tab', { tab_id: tabId }).catch(() => undefined);
  }
}

function median(values: number[]): number {
  const sorted = [...values].sort((x, y) => x - y);
  return sorted[Math.floor(sorted.length / 2)] ?? NaN;
}

function range(values: number[]): string {
  const lo = Math.min(...values);
  const hi = Math.max(...values);
  return lo === hi ? String(lo) : lo + '-' + hi;
}

function markdownTable(runs: ScenarioResult[][]): string {
  const ids = runs[0]?.map((r) => r.id) ?? [];
  const lines = [
    '| Scenario | Row | Expected | Server hits (median, range) | Server excess over expected | Ledger upstream L/P/shared | Ledger duplicateUpstream (per key) | Ledger endpointDuplicates | satisfiedByDedup | Ledger upstream == server (runs) | duplicateUpstream == server excess (runs) | endpointDuplicates == server excess (runs) |',
    '|---|---|---|---|---|---|---|---|---|---|---|---|',
  ];
  for (const id of ids) {
    const per = runs.map((run) => run.find((r) => r.id === id)).filter((r): r is ScenarioResult => r !== undefined);
    const first = per[0]!;
    const hits = per.map((r) => r.serverHits);
    const l = per.map((r) => r.ledger.landscapeUpstream);
    const p = per.map((r) => r.ledger.portraitUpstream);
    const sh = per.map((r) => r.ledger.sharedUpstream);
    const epDup = per.map((r) => r.ledger.endpointDuplicates);
    const epAgree = per.filter((r) => r.ledger.endpointDuplicates === Math.max(0, r.serverHits - r.expectedHits)).length;
    const dup = per.map((r) => r.ledger.duplicateUpstream);
    const sat = per.map((r) => r.ledger.satisfiedByDedup);
    const agree = per.filter((r) => r.ledgerMatchesServer).length;
    const excess = per.map((r) => Math.max(0, r.serverHits - r.expectedHits));
    const dupAgree = per.filter((r) => r.ledger.duplicateUpstream === Math.max(0, r.serverHits - r.expectedHits)).length;
    lines.push('| ' + id + ' ' + first.title + ' | ' + first.row + ' | ' + first.expectedHits + ' | ' + median(hits) + ' (' + range(hits) + ') | ' + median(excess) + ' | ' +
      median(l) + '/' + median(p) + '/' + median(sh) + ' | ' + median(dup) + ' (' + range(dup) + ') | ' + median(epDup) + ' (' + range(epDup) + ') | ' +
      median(sat) + ' (' + range(sat) + ') | ' + agree + '/' + per.length + ' | ' + dupAgree + '/' + per.length + ' | ' + epAgree + '/' + per.length + ' |');
  }
  return lines.join('\n') + '\n';
}

const args = parseArgs(process.argv.slice(2));
fs.mkdirSync(args.out, { recursive: true });
const counter = new HitCounter();
const servers = startServers(counter);
const scenarios = SCENARIOS.filter((s) => !args.only || args.only.has(s.id));
const allRuns: ScenarioResult[][] = [];
try {
  for (let run = 1; run <= args.runs; run += 1) {
    const session = await launchElectronSession({
      appRoot: args.appRoot,
      initialUrl: servers.origins.a + '/idle',
      extraArgs: ['--ozone-platform=headless', '--ozone-override-screen-size=1480,920'],
      readyTimeoutMs: 30_000,
    });
    const results: ScenarioResult[] = [];
    try {
      for (const s of scenarios) {
        const result = await runScenario(session.ctl, counter, servers.origins, s).catch((err: unknown) => ({
          id: s.id, row: s.row, title: s.title, expectedHits: s.expectedHits, serverHits: -1, serverHitsByPath: {}, distinctBodies: 0,
          ledger: { landscapeUpstream: -1, portraitUpstream: -1, sharedUpstream: -1, upstream: -1, satisfiedByDedup: -1, duplicateUpstream: -1, endpointDuplicates: -1, byTargetType: {},
            resourceTypes: {}, ledgeredViewports: 0, observedTargetTypes: [], commandFailures: {}, dedupKeyMismatches: 0 },
          ledgerMatchesServer: false, panesReady: { portrait: false, landscape: false }, interact: null,
          paneProbes: { portrait: null, landscape: null }, error: err instanceof Error ? err.message : String(err),
        }));
        results.push(result);
        console.log(JSON.stringify({ run, id: result.id, serverHits: result.serverHits, ledger: result.ledger.upstream,
          dup: result.ledger.duplicateUpstream, epDup: result.ledger.endpointDuplicates, sat: result.ledger.satisfiedByDedup, error: result.error }));
      }
    } finally {
      await session.close();
    }
    fs.writeFileSync(path.join(args.out, 'run-' + run + '.json'), JSON.stringify({ run, at: new Date().toISOString(), results }, null, 2));
    allRuns.push(results);
  }
  const table = markdownTable(allRuns);
  fs.writeFileSync(path.join(args.out, 'summary.md'), table);
  fs.writeFileSync(path.join(args.out, 'summary.json'), JSON.stringify({ runs: allRuns.length, table }, null, 2));
  console.log(table);
} finally {
  servers.stop();
}
