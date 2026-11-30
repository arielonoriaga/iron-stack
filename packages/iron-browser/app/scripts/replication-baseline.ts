import fs from 'node:fs';
import crypto from 'node:crypto';
import path from 'node:path';
import { launchElectronSession } from '../test/e2e/lib/electron-harness';
import type { ControlSocketClientApi } from '../test/e2e/lib/types';
import { evalPane, sleep } from './harness-pane-eval';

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
  suite?: typeof SUITE.p2 | typeof SUITE.iso;
  session?: 'shared' | 'isolated';
  clicks?: string[];
  dedup?: DedupOption;
  expectedDivergences?: number;
}

interface DedupOption {
  mode?: 'symmetric' | 'leader';
  follower_policy?: 'fail-closed' | 'fail-open';
  follower_deadline_ms?: number;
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
  blockedByPolicy?: number;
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
  sessionMode?: string | null;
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
    blockedByPolicy: number;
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
  sessionMode: string | null;
  dedup: DedupOption | null;
  expectedDivergences: number | null;
  divergences: Array<{ viewport: string; summary: string; detail?: string }>;
  panesReady: Record<Pane, boolean>;
  interact: unknown;
  paneProbes: Record<Pane, unknown>;
  paneStatesEqual: boolean | null;
  unequalPaneStates?: unknown[] | null;
  navigationEvents: Record<string, number>;
  error?: string;
}

const SUITE = { p1: 'p1', p2: 'p2', iso: 'iso' } as const;
const PANES: readonly Pane[] = ['portrait', 'landscape'];
const VIEWPORT_AGNOSTIC_STATE =
  '{url:location.pathname+location.search,' +
  'testIds:[...document.querySelectorAll("[data-testid]")].map((e)=>[e.dataset.testid,(e.textContent||"").trim()]),' +
  'forms:[...document.querySelectorAll("input,textarea,select")].map((e)=>[e.id||e.name,e.type==="checkbox"||e.type==="radio"?e.checked:e.value]),' +
  'session:Object.keys(sessionStorage).sort().map((k)=>[k,sessionStorage.getItem(k)])}';
const RELOAD_FOLLOWER_PANE = 'reload-follower-pane';
const FOLLOWER_ONLY_ROUTE_CHANGE = 'follower-only-route-change';
const FOLLOWER_ROUTE_CHANGE_SCRIPT = "(history.pushState({},'',location.pathname+'?view=follower-only'),dispatchEvent(new PopStateEvent('popstate')),true)";
const RELOAD_AFTER_SETTLE_MS = 1000;
const DIVERGENCE_PATH_DIGEST_HEX_CHARS = 16;
const THROTTLED_LOAD_PATH = '/load/p2thr';
const THROTTLED_FOLLOWER_DELAY_MS = 3500;
const DELAY_MS_BY_ENDPOINT: ReadonlyMap<string, number> = new Map([['/api/p2slow', 10_000]]);
const SUITES: ReadonlySet<string> = new Set(Object.values(SUITE));
const DEDUP_MODES: ReadonlySet<string> = new Set(['symmetric', 'leader']);
const DIVERGENCE_EVENT_KIND = 'divergence';

function parseArgs(argv: string[]) {
  const get = (flag: string) => {
    const i = argv.indexOf(flag);
    return i >= 0 ? argv[i + 1] : undefined;
  };
  const out = get('--out');
  if (!out) {
    throw new Error('usage: bun scripts/replication-baseline.ts --out <dir> [--runs 3] [--only id,id] [--suite p1|p2] [--dedup-mode symmetric|leader] [--app <app root>]');
  }
  const only = get('--only');
  const suite = get('--suite') ?? SUITE.p1;
  if (!SUITES.has(suite)) throw new Error('--suite must be p1, p2 or iso');
  const dedupMode = get('--dedup-mode') as DedupOption['mode'];
  if (dedupMode !== undefined && !DEDUP_MODES.has(dedupMode)) {
    throw new Error('--dedup-mode must be symmetric or leader');
  }
  return {
    out,
    suite,
    dedupMode,
    runs: Number(get('--runs') ?? 3),
    only: only ? new Set(only.split(',')) : null,
    appRoot: get('--app'),
  };
}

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

const PORTRAIT = "matchMedia('(orientation: portrait)').matches";

function heartbeatPage(id: string, delayedPaneExpr: string): string {
  return html('<p>heartbeat</p>',
    'window.__ready=true;let beat=0;setTimeout(()=>{const t=setInterval(()=>{beat++;window.__fired++;' +
      postJson('/api/' + id, '{beat}') + ';if(beat>=5)clearInterval(t);},2000);},(' + delayedPaneExpr + ')?5000:0);');
}

function keypadPage(id: string): string {
  return html(
    '<div id=pad>' + ['1', '2', '3', '4'].map((d) => '<button class=k id=k' + d + '>' + d + '</button>').join('') +
      '<button class=k id=ok>OK</button></div><style>.k{width:30vw;height:18vh;font-size:24px}</style>',
    "window.__ready=true;let pin='';document.querySelectorAll('.k').forEach((b)=>b.addEventListener('click',()=>{" +
      "if(b.id==='ok'){window.__fired++;" + postJson('/api/' + id, '{pin}') + ";pin='';}else{pin+=b.textContent;}}));",
  );
}

function wsPage(o: Origins, id: string, onClick: string, extra = '', openDelayExpr = 'false'): string {
  return clickPage(onClick,
    "const go=()=>{window.__ws=new WebSocket('" + o.wsA + '/ws/' + id + "');window.__ws.onopen=()=>{window.__ready=true;" + extra + '};};' +
      'if(' + openDelayExpr + '){setTimeout(go,1500);}else{go();}');
}

const WS_HEARTBEAT = "let beat=0;setTimeout(()=>{const t=setInterval(()=>{beat++;window.__fired++;window.__ws.send('hb-'+beat);if(beat>=5)clearInterval(t);},2000);},(" +
  PORTRAIT + ')?3000:0);';

const followerOnlyPage = (id: string) =>
  clickPage('if(' + PORTRAIT + '){' + postJson('/api/' + id, "{only:'portrait'}") + '}');

SCENARIOS.push(
  { id: 'iso', row: 'isolated', title: 'isolated-session dual tab: fetch POST on one click (no dedup gate)', expectedHits: 1, gesture: true,
    settleMs: 3000, suite: 'iso', session: 'isolated', page: () => clickPage(postJson('/api/iso', '{a:1}')) },
  { id: 'p2bet', row: 'P2a', title: 'leader: bet POST on one click', expectedHits: 1, gesture: true, settleMs: 3000, suite: 'p2',
    expectedDivergences: 0, page: () => clickPage(postJson('/api/p2bet', '{amount:5}')) },
  { id: 'p2dbl', row: 'P2a', title: 'leader: bet POST on double click (two clicks)', expectedHits: 2, gesture: true, settleMs: 3000, suite: 'p2',
    expectedDivergences: 0, clicks: ['#go', '#go'], page: () => clickPage(postJson('/api/p2dbl', '{amount:5}')) },
  { id: 'p2pin', row: 'P2b', title: 'leader: keypad 1-2-3-4 then OK posts the PIN', expectedHits: 1, gesture: true, settleMs: 3000, suite: 'p2',
    expectedDivergences: 0, clicks: ['#k1', '#k2', '#k3', '#k4', '#ok'], page: () => keypadPage('p2pin') },
  { id: 'p2hbl', row: 'P2c', title: 'leader: heartbeat POST every 2 s x5, follower timer 5 s late', expectedHits: 5, gesture: false, settleMs: 19000,
    suite: 'p2', expectedDivergences: 0, page: () => heartbeatPage('p2hbl', PORTRAIT) },
  { id: 'p2hbe', row: 'P2c', title: 'leader: heartbeat POST every 2 s x5, follower timer 5 s early', expectedHits: 5, gesture: false, settleMs: 19000,
    suite: 'p2', expectedDivergences: 0, page: () => heartbeatPage('p2hbe', '!' + PORTRAIT) },
  { id: 'p2foc', row: 'P2d', title: 'leader: follower-only POST (matchMedia portrait), fail-closed', expectedHits: 0, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 1, dedup: { mode: 'leader', follower_policy: 'fail-closed' }, page: () => followerOnlyPage('p2foc') },
  { id: 'p2foo', row: 'P2d', title: 'leader: follower-only POST (matchMedia portrait), fail-open', expectedHits: 1, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 1, dedup: { mode: 'leader', follower_policy: 'fail-open' }, page: () => followerOnlyPage('p2foo') },
  { id: 'p2frl', row: 'P2e', title: 'leader: click, follower-only reload, click again (one upstream per click)', expectedHits: 2, gesture: true,
    settleMs: 3000, suite: 'p2', expectedDivergences: 0, clicks: ['#go', RELOAD_FOLLOWER_PANE, '#go'],
    page: () => clickPage(postJson('/api/p2frl', '{amount:5}')) },
  { id: 'p2slow', row: 'P2f', title: 'leader: bet POST answered after 10 s (beyond the 8 s in-flight timer)', expectedHits: 1, gesture: true,
    settleMs: 13000, suite: 'p2', expectedDivergences: 0,
    page: () => clickPage(postJson('/api/p2slow', '{amount:5}') + '.then((r)=>r.json()).then(()=>{window.__answered=(window.__answered||0)+1;})') },
  { id: 'p2redir', row: 'P2g', title: 'leader: submit POST then location.href redirect in both panes', expectedHits: 1, gesture: true,
    settleMs: 5000, suite: 'p2', expectedDivergences: 0,
    page: () => clickPage(postJson('/api/p2redir', '{amount:5}') + ".then(()=>{location.href='/idle';})") },
  { id: 'p2thr', row: 'P2h', title: 'leader: mirrored navigation, follower document served 3.5 s late, load-time POST', expectedHits: 1, gesture: true,
    settleMs: 12000, suite: 'p2', expectedDivergences: 0,
    page: () => clickPage('if(!' + PORTRAIT + "){location.href='" + THROTTLED_LOAD_PATH + "';}") },
  { id: 'p2prg', row: 'P3a', title: 'leader: classic form POST answered 303 then GET (post-redirect-get)', expectedHits: 1, gesture: true,
    settleMs: 4000, suite: 'p2', expectedDivergences: 0,
    page: () => html('<form method=post action=' + PRG_ENDPOINT + '><input type=hidden name=q value=1><button id=go>go</button></form>', 'window.__ready=true;') },
  { id: 'p4nonce', row: 'P4a', title: 'leader fail-open: fetch POST with unfamiliar random field (x_nonce)', expectedHits: 1, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 0, dedup: { mode: 'leader', follower_policy: 'fail-open' },
    page: () => clickPage(postJson('/api/p4nonce', '{a:1,x_nonce:crypto.randomUUID()}')) },
  { id: 'p4seq', row: 'P4a', title: 'leader fail-open: fetch POST with client timestamp (clientSeqId)', expectedHits: 1, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 0, dedup: { mode: 'leader', follower_policy: 'fail-open' },
    page: () => clickPage(postJson('/api/p4seq', '{a:1,clientSeqId:Date.now()}')) },
  { id: 'p4device', row: 'P4b', title: 'leader fail-open: fetch POST with viewport-specific field (deviceType)', expectedHits: 1, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 0, dedup: { mode: 'leader', follower_policy: 'fail-open' },
    page: () => clickPage(postJson('/api/p4device', "{a:1,deviceType:matchMedia('(orientation: portrait)').matches?'mobile':'desktop'}")) },
  { id: 'p5wsown', row: 'P5a', title: 'leader: follower opens the WebSocket 1.5 s before the leader, one frame on click', expectedHits: 1,
    gesture: true, settleMs: 3000, suite: 'p2', expectedDivergences: 0,
    page: (o) => wsPage(o, 'p5wsown', "window.__ws.send('click-1')", '', '!' + PORTRAIT) },
  { id: 'p5wshb', row: 'P5a', title: 'leader: WebSocket heartbeat every 2 s x5, follower timer 3 s late', expectedHits: 5, gesture: false,
    settleMs: 19000, suite: 'p2', expectedDivergences: 0, page: (o) => wsPage(o, 'p5wshb', '', WS_HEARTBEAT) },
  { id: 'p5wsfoc', row: 'P5b', title: 'leader: follower-only WebSocket frame, fail-closed', expectedHits: 0, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 1, dedup: { mode: 'leader', follower_policy: 'fail-closed' },
    page: (o) => wsPage(o, 'p5wsfoc', 'if(' + PORTRAIT + "){window.__ws.send('only-portrait');}") },
  { id: 'p5wsfoo', row: 'P5b', title: 'leader: follower-only WebSocket frame, fail-open', expectedHits: 1, gesture: true, settleMs: 10000,
    suite: 'p2', expectedDivergences: 1, dedup: { mode: 'leader', follower_policy: 'fail-open' },
    page: (o) => wsPage(o, 'p5wsfoo', 'if(' + PORTRAIT + "){window.__ws.send('only-portrait');}") },
  { id: 'p6tab', row: 'P6', title: 'leader: "open in another tab" guard over BroadcastChannel and localStorage', expectedHits: 0, gesture: false,
    settleMs: 2500, suite: SUITE.p2, expectedDivergences: 0,
    page: () => html('<p>p6tab</p>',
      "const show=()=>{if(document.querySelector('[data-testid=dup-tab]'))return;const d=document.createElement('div');d.dataset.testid='dup-tab';" +
      "d.textContent='already open in another tab';document.body.appendChild(d);};" +
      "const bc=new BroadcastChannel('p6tab');bc.onmessage=(e)=>{window.__guardBc=true;show();if(e.data==='hello')bc.postMessage('here');};bc.postMessage('hello');" +
      "addEventListener('storage',(e)=>{if(e.key==='p6tab-lock'){window.__guardLs=true;show();}});localStorage.setItem('p6tab-lock',String(Math.random()));" +
      "navigator.locks.request('p6tab-leader',{ifAvailable:true},(lock)=>{if(!lock){window.__guardLock=true;show();return;}return new Promise(()=>{});});" +
      'window.__ready=true;') },
  { id: 'p7lead', row: 'P7', title: 'leader: route change in the follower only (SPA fetches on popstate)', expectedHits: 0, gesture: true,
    settleMs: 3000, suite: SUITE.p2, clicks: [FOLLOWER_ONLY_ROUTE_CHANGE],
    page: () => html('<p data-testid="route"></p>',
      "const render=()=>{document.querySelector('[data-testid=route]').textContent=location.search||'home';};render();" +
      "const report=(why)=>fetch('/api/p7lead',{method:'POST',body:why+':'+location.search});" +
      "if(location.search)report('load');" +
      "addEventListener('popstate',()=>{render();report('route');});" +
      'window.__ready=true;') },
  { id: 'p7sym', row: 'P7', title: 'symmetric: route change in one pane is still synced to the other', expectedHits: 1, gesture: true,
    settleMs: 3000, suite: SUITE.p2, clicks: [FOLLOWER_ONLY_ROUTE_CHANGE], dedup: { mode: 'symmetric' },
    page: () => html('<p data-testid="route"></p>',
      "const render=()=>{document.querySelector('[data-testid=route]').textContent=location.search||'home';};render();" +
      "const report=(why)=>fetch('/api/p7sym',{method:'POST',body:why+':'+location.search});" +
      "if(location.search)report('load');" +
      "addEventListener('popstate',()=>{render();report('route');});" +
      'window.__ready=true;') },
  { id: 'p7bounce', row: 'P7', title: 'leader: follower router redirects back after every pull-back (portrait-shaped pane only)', expectedHits: 0, gesture: true,
    settleMs: 9000, suite: SUITE.p2, clicks: [FOLLOWER_ONLY_ROUTE_CHANGE],
    page: () => html('<p>p7bounce</p>',
      "const report=()=>fetch('/api/p7bounce',{method:'POST',body:location.search});" +
      "addEventListener('popstate',()=>{report();if(!location.search&&innerHeight>innerWidth)setTimeout(()=>history.replaceState({},'',location.pathname+'?view=narrow'),100);});" +
      'window.__ready=true;') },
  { id: 'p3iso', row: 'P3b', title: 'leader: isolated-session dual tab, fetch POST on one click', expectedHits: 1, gesture: true, settleMs: 3000,
    suite: 'p2', session: 'isolated', expectedDivergences: 0, page: () => clickPage(postJson('/api/p3iso', '{a:1}')) },
);

const PRG_ENDPOINT = '/api/p2prg';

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

const READ_ONLY_METHODS = new Set(['GET', 'HEAD', 'OPTIONS']);

function isApiMutation(method: string, path: string): boolean {
  return !READ_ONLY_METHODS.has(method) && path.startsWith('/api/');
}

async function respondToMutation(counter: HitCounter, req: Request, url: URL, noStore: Record<string, string>): Promise<Response> {
  const p = url.pathname;
  counter.record(req.method + ' ' + p, await req.text());
  await sleep(DELAY_MS_BY_ENDPOINT.get(p) ?? 0);
  const redirect = redirectFirstHop(url, noStore);
  if (redirect) return redirect;
  if (p === PRG_ENDPOINT) return new Response(null, { status: 303, headers: { location: '/idle', ...noStore } });
  if (p === '/api/r2') return new Response(html('<p id=done>submitted</p>'), { headers: { 'content-type': 'text/html', ...noStore } });
  return Response.json({ ok: true }, { headers: noStore });
}

function startServers(counter: HitCounter) {
  const pageFor = new Map<string, Scenario>(SCENARIOS.map((s) => [s.id, s]));
  let origins: Origins = { a: '', b: '', wsA: '' };
  const respond = async (req: Request, server: { upgrade: (r: Request, o: { data: { path: string } }) => boolean }) => {
    const url = new URL(req.url);
    const p = url.pathname;
    if (p.startsWith('/ws/') && server.upgrade(req, { data: { path: p } })) return undefined;
    const noStore = { 'cache-control': 'no-store' };
    if (isApiMutation(req.method, p)) return respondToMutation(counter, req, url, noStore);
    if (p === THROTTLED_LOAD_PATH) return throttledLoadPage(noStore);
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
    blockedByPolicy: sum((k) => k.blockedByPolicy ?? 0),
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

async function clickMirrored(ctl: ControlSocketClientApi, tabId: string, selectors: string[]): Promise<unknown> {
  const replies: unknown[] = [];
  for (const selector of selectors) {
    if (selector === FOLLOWER_ONLY_ROUTE_CHANGE) {
      replies.push({ followerRouteChanged: await evalPane(ctl, tabId, 'portrait', FOLLOWER_ROUTE_CHANGE_SCRIPT).catch((e) => String(e)) });
      continue;
    }
    if (selector === RELOAD_FOLLOWER_PANE) {
      await sleep(RELOAD_AFTER_SETTLE_MS);
      await evalPane(ctl, tabId, 'portrait', '(window.__ready=false,location.reload(),true)').catch(() => undefined);
      replies.push({ followerReloaded: await waitPanesReady(ctl, tabId, 10_000) });
      continue;
    }
    replies.push(await ctl.request('browser_interact', { tab_id: tabId, action: 'click', selector, viewport: 'landscape', mirror: true }));
  }
  return replies.length === 1 ? replies[0] : replies;
}

let throttledLoads = 0;

async function throttledLoadPage(headers: Record<string, string>): Promise<Response> {
  throttledLoads += 1;
  const followerCopyOfMirroredNavigation = throttledLoads % 2 === 0;
  if (followerCopyOfMirroredNavigation) await sleep(THROTTLED_FOLLOWER_DELAY_MS);
  return new Response(html('<p>load</p>', 'window.__ready=true;' + postJson('/api/p2thr', '{load:1}') + ';'), { headers: { 'content-type': 'text/html', ...headers } });
}

function divergencePathDigest(pathname: string): string {
  return 'path#' + crypto.createHash('sha256').update(pathname).digest('hex').slice(0, DIVERGENCE_PATH_DIGEST_HEX_CHARS);
}

async function scenarioDivergences(ctl: ControlSocketClientApi, tabId: string, id: string): Promise<ScenarioResult['divergences']> {
  const events = await ctl
    .request<{ events?: Array<{ kind: string; viewport: string; summary: string; detail?: string }> }>('browser_events', {
      tab_id: tabId,
      domain: 'http_dedup',
      limit: 200,
    })
    .catch(() => ({ events: [] }));
  const digests = ['/api/' + id, '/ws/' + id].map(divergencePathDigest);
  return (events.events ?? [])
    .filter((e) => e.kind === DIVERGENCE_EVENT_KIND && digests.some((digest) => e.summary.includes(digest)))
    .map((e) => ({ viewport: e.viewport, summary: e.summary, detail: e.detail }));
}

async function countNavigationEvents(ctl: ControlSocketClientApi, tabId: string): Promise<Record<string, number>> {
  const reply = await ctl
    .request<{ events?: Array<{ kind: string }> }>('browser_events', { tab_id: tabId, domain: 'navigation', limit: 200 })
    .catch(() => ({ events: [] }));
  const counts: Record<string, number> = {};
  for (const e of reply.events ?? []) counts[e.kind] = (counts[e.kind] ?? 0) + 1;
  return counts;
}

async function comparePaneStates(
  ctl: ControlSocketClientApi,
  tabId: string,
): Promise<{ equal: boolean | null; states: unknown[] | null }> {
  const states = await Promise.all(PANES.map((pane) => evalPane(ctl, tabId, pane, VIEWPORT_AGNOSTIC_STATE).catch(() => null)));
  if (states.some((state) => state === null)) return { equal: null, states };
  const equal = JSON.stringify(states[0]) === JSON.stringify(states[1]);
  return { equal, states: equal ? null : states };
}

async function runScenario(ctl: ControlSocketClientApi, counter: HitCounter, origins: Origins, s: Scenario, dedupMode: DedupOption['mode']): Promise<ScenarioResult> {
  counter.reset();
  const dedup: DedupOption | null = s.dedup ?? (dedupMode ? { mode: dedupMode } : null);
  const opened = await ctl.request<{ tab: { id: string } | null }>('browser_open', {
    url: origins.a + '/s/' + s.id,
    mode: 'dual',
    session: s.session ?? 'shared',
    ...(dedup ? { dedup } : {}),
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
      interact = await clickMirrored(ctl, tabId, s.clicks ?? [s.id === 'r1' || s.id === 'r1b' ? '#f' : '#go']);
    }
    await sleep(s.settleMs);
    const divergences = await scenarioDivergences(ctl, tabId, s.id);
    const reply = await ctl
      .request<EffectsReply>('browser_effects', { tab_id: tabId, limit: 500 })
      .catch((): EffectsReply => ({ summary: { keys: [] }, entries: [] }) as unknown as EffectsReply);
    const server = counter.forScenario(s.id);
    const ledger = summarizeLedger(reply, s.id);
    const paneProbes: Record<Pane, unknown> = { portrait: null, landscape: null };
    if (s.id !== 'r2') {
      for (const pane of ['portrait', 'landscape'] as const) {
        paneProbes[pane] = await evalPane(ctl, tabId, pane,
          '{fired:window.__fired,answered:window.__answered||0,down:window.__down,guardBc:!!window.__guardBc,guardLs:!!window.__guardLs,guardLock:!!window.__guardLock,flushed:window.__flushed||0,dupTabNotice:!!document.querySelector("[data-testid=dup-tab]")}').catch((e) => String(e));
      }
    }
    const { equal: paneStatesEqual, states: unequalPaneStates } = await comparePaneStates(ctl, tabId);
    const navigationEvents = await countNavigationEvents(ctl, tabId);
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
      sessionMode: reply.sessionMode ?? null,
      dedup,
      expectedDivergences: s.expectedDivergences ?? null,
      divergences,
      panesReady,
      interact,
      paneProbes,
      paneStatesEqual,
      unequalPaneStates,
      navigationEvents,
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

function p2Table(runs: ScenarioResult[][]): string {
  const ids = runs[0]?.map((r) => r.id) ?? [];
  const lines = [
    '| Scenario | Row | Dedup | Expected upstream | Server hits per run | Ledger L/P upstream per run | Follower satisfied by leader per run | Blocked by policy per run | Divergence events per run (expected) | Server == expected (runs) | Pane states equal (runs) |',
    '|---|---|---|---|---|---|---|---|---|---|---|',
  ];
  for (const id of ids) {
    const per = runs.map((run) => run.find((r) => r.id === id)).filter((r): r is ScenarioResult => r !== undefined);
    const first = per[0]!;
    const list = (f: (r: ScenarioResult) => string | number) => per.map(f).join(', ');
    lines.push('| ' + id + ' ' + first.title + ' | ' + first.row + ' | ' + JSON.stringify(first.dedup) + ' | ' + first.expectedHits + ' | ' +
      list((r) => r.serverHits) + ' | ' + list((r) => r.ledger.landscapeUpstream + '/' + r.ledger.portraitUpstream) + ' | ' +
      list((r) => r.ledger.satisfiedByDedup) + ' | ' + list((r) => r.ledger.blockedByPolicy) + ' | ' + list((r) => r.divergences.length) + ' (' + (first.expectedDivergences ?? '-') + ') | ' +
      per.filter((r) => r.serverHits === r.expectedHits).length + '/' + per.length + ' | ' +
      per.filter((r) => r.paneStatesEqual === true).length + '/' + per.length + ' |');
  }
  return lines.join('\n') + '\n';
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
const scenarios = SCENARIOS.filter((s) => (args.only ? args.only.has(s.id) : (s.suite ?? SUITE.p1) === args.suite));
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
        const result = await runScenario(session.ctl, counter, servers.origins, s, args.dedupMode).catch((err: unknown) => ({
          id: s.id, row: s.row, title: s.title, expectedHits: s.expectedHits, serverHits: -1, serverHitsByPath: {}, distinctBodies: 0,
          ledger: { landscapeUpstream: -1, portraitUpstream: -1, sharedUpstream: -1, upstream: -1, satisfiedByDedup: -1, blockedByPolicy: -1, duplicateUpstream: -1, endpointDuplicates: -1, byTargetType: {},
            resourceTypes: {}, ledgeredViewports: 0, observedTargetTypes: [], commandFailures: {}, dedupKeyMismatches: 0 },
          ledgerMatchesServer: false, sessionMode: null, dedup: null, expectedDivergences: null, divergences: [], panesReady: { portrait: false, landscape: false }, interact: null,
          paneProbes: { portrait: null, landscape: null }, paneStatesEqual: null, navigationEvents: {}, error: err instanceof Error ? err.message : String(err),
        }));
        results.push(result);
        console.log(JSON.stringify({ run, id: result.id, serverHits: result.serverHits, ledger: result.ledger.upstream, divergences: result.divergences.length,
          dup: result.ledger.duplicateUpstream, epDup: result.ledger.endpointDuplicates, sat: result.ledger.satisfiedByDedup, error: result.error }));
      }
    } finally {
      await session.close();
    }
    fs.writeFileSync(path.join(args.out, 'run-' + run + '.json'), JSON.stringify({ run, at: new Date().toISOString(), results }, null, 2));
    allRuns.push(results);
  }
  const table = args.suite === SUITE.p2 ? p2Table(allRuns) : markdownTable(allRuns);
  fs.writeFileSync(path.join(args.out, 'summary.md'), table);
  fs.writeFileSync(path.join(args.out, 'summary.json'), JSON.stringify({ runs: allRuns.length, table }, null, 2));
  console.log(table);
} finally {
  servers.stop();
}
