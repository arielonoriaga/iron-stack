import fs from 'node:fs';
import path from 'node:path';
import { launchElectronSession } from '../test/e2e/lib/electron-harness';
import { evalPane, type HarnessPane as Pane, sleep } from './harness-pane-eval';

const GRID = { columns: 10, rows: 8 } as const;
const PANES_READY_TIMEOUT_MS = 15_000;
const PANES_READY_POLL_MS = 150;
const SETTLE_MS = 1500;
const VIEWPORT = { portrait: { width: 390, height: 844 }, landscape: { width: 1280, height: 720 } } as const;

const OVERLAY_PAGE = `<!doctype html><html><head><meta name="viewport" content="width=device-width"><style>
html,body{margin:0;height:100%;overflow:hidden;background:#123}
canvas{position:fixed;inset:0;width:100vw;height:100vh}
#grid{position:fixed;display:grid;grid-template-columns:repeat(${GRID.columns},1fr)}
#grid button{background:transparent;border:0;padding:0;margin:0}
@media (orientation:landscape){#grid{left:55vw;top:10vh;width:40vw;height:80vh}}
@media (orientation:portrait){#grid{left:5vw;top:45vh;width:90vw;height:50vh}}
</style></head><body><canvas id="stage"></canvas><div id="grid"></div><script>
window.__selected=[];window.__events=[];window.__canvasClicks=[];window.__buttonClicks=0;
var grid=document.getElementById('grid');
for(var n=1;n<=${GRID.columns * GRID.rows};n++){var b=document.createElement('button');b.setAttribute('aria-label','Número '+n);b.dataset.n=n;
b.addEventListener('click',function(e){window.__buttonClicks++;var v=Number(e.currentTarget.dataset.n);var i=window.__selected.indexOf(v);if(i<0)window.__selected.push(v);else window.__selected.splice(i,1);});grid.appendChild(b);}
var stage=document.getElementById('stage');
function draw(){stage.width=innerWidth;stage.height=innerHeight;var c=stage.getContext('2d');c.fillStyle='#223';c.fillRect(0,0,innerWidth,innerHeight);
var h=window.__hole();c.fillStyle='#000';c.beginPath();c.arc(h.x,h.y,h.r,0,7);c.fill();}
window.__hole=function(){return innerWidth>innerHeight?{x:innerWidth*0.25,y:innerHeight*0.5,r:innerHeight*0.2}:{x:innerWidth*0.5,y:innerHeight*0.25,r:innerWidth*0.3};};
stage.addEventListener('click',function(e){window.__canvasClicks.push({x:e.clientX/innerWidth,y:e.clientY/innerHeight});});
['pointerdown','mousedown','pointerup','mouseup','click'].forEach(function(t){document.addEventListener(t,function(e){var el=e.target;window.__events.push(t+':'+(el.getAttribute&&el.getAttribute('aria-label')||el.tagName.toLowerCase())+'@'+Math.round(performance.now())+'/'+e.detail+'/'+Math.round(e.clientX)+','+Math.round(e.clientY));},true);});
['blur','focus'].forEach(function(t){window.addEventListener(t,function(){window.__events.push(t+'@'+Math.round(performance.now()));});});draw();window.__ready=true;
</script></body></html>`;

interface Expected {
  selected: number[];
  canvasClicks: number;
  buttonClicks: number;
}
interface PaneState extends Expected {
  events: string[];
}

async function waitPanesReady(ctl: Parameters<typeof evalPane>[0], tabId: string): Promise<boolean> {
  const deadline = Date.now() + PANES_READY_TIMEOUT_MS;
  while (Date.now() < deadline) {
    const ready = await Promise.all((['portrait', 'landscape'] as const).map((p) => evalPane(ctl, tabId, p, 'window.__ready===true').catch(() => false)));
    if (ready.every((r) => r === true)) return true;
    await sleep(PANES_READY_POLL_MS);
  }
  return false;
}

const out = process.argv[process.argv.indexOf('--out') + 1] ?? '.';
fs.mkdirSync(out, { recursive: true });
const server = Bun.serve({ port: 0, fetch: () => new Response(OVERLAY_PAGE, { headers: { 'content-type': 'text/html; charset=utf-8' } }) });
const session = await launchElectronSession({
  initialUrl: 'http://127.0.0.1:' + server.port + '/idle',
  extraArgs: ['--ozone-platform=headless', '--ozone-override-screen-size=1920,1080'],
  readyTimeoutMs: 30_000,
});
const paneState = async (ctl: Parameters<typeof evalPane>[0], tabId: string, pane: Pane) =>
  evalPane(ctl, tabId, pane, '{selected:window.__selected.slice().sort(function(a,b){return a-b}),canvasClicks:window.__canvasClicks.length,buttonClicks:window.__buttonClicks,events:window.__events}');
const reset = '(window.__selected=[],window.__events=[],window.__canvasClicks=[],window.__buttonClicks=0,true)';

try {
  const ctl = session.ctl;
  const opened = await ctl.request<{ tab: { id: string } | null }>('browser_open', {
    url: 'http://127.0.0.1:' + server.port + '/kenox',
    mode: 'dual',
    portrait_size: VIEWPORT.portrait,
    landscape_size: VIEWPORT.landscape,
  });
  const tabId = opened.tab?.id;
  if (!tabId) throw new Error('browser_open returned no tab');
  await ctl.waitForTabReady(tabId, { timeoutMs: 15_000 });
  if (!(await waitPanesReady(ctl, tabId))) throw new Error('panes never became ready');

  const centerOf = (pane: Pane, expr: string) => evalPane(ctl, tabId, pane, expr) as Promise<{ x: number; y: number }>;
  const buttonCenter = (n: number) =>
    '(function(){var r=document.querySelector(\'[aria-label="Número ' + n + '"]\').getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+r.height/2};})()';
  const fixed = (x: number, y: number) => async () => ({ x, y });
  const untouched: Expected = { selected: [], canvasClicks: 0, buttonClicks: 0 };
  const canvasOnce: Expected = { selected: [], canvasClicks: 1, buttonClicks: 0 };
  const seven: Expected = { selected: [7], canvasClicks: 0, buttonClicks: 1 };
  const cases: Array<{ name: string; source: Pane; point: () => Promise<{ x: number; y: number }>; expect: Record<Pane, Expected> }> = [
    { name: 'landscape-hole-over-portrait-grid', source: 'landscape', point: () => centerOf('landscape', 'window.__hole()'), expect: { landscape: canvasOnce, portrait: untouched } },
    { name: 'portrait-canvas-over-landscape-grid', source: 'portrait', point: fixed(312, 169), expect: { portrait: canvasOnce, landscape: untouched } },
    { name: 'landscape-numero-7', source: 'landscape', point: () => centerOf('landscape', buttonCenter(7)), expect: { landscape: seven, portrait: seven } },
    { name: 'portrait-numero-7', source: 'portrait', point: () => centerOf('portrait', buttonCenter(7)), expect: { portrait: seven, landscape: seven } },
    { name: 'landscape-canvas-top-bar', source: 'landscape', point: fixed(VIEWPORT.landscape.width / 2, 20), expect: { landscape: canvasOnce, portrait: canvasOnce } },
    { name: 'portrait-canvas-top-bar', source: 'portrait', point: fixed(VIEWPORT.portrait.width / 2, 20), expect: { portrait: canvasOnce, landscape: canvasOnce } },
    { name: 'portrait-hole-over-landscape-canvas', source: 'portrait', point: () => centerOf('portrait', 'window.__hole()'), expect: { portrait: canvasOnce, landscape: canvasOnce } },
  ];
  const results: Record<string, unknown> = {};
  const failures: string[] = [];
  for (const c of cases) {
    await Promise.all((['portrait', 'landscape'] as const).map((p) => evalPane(ctl, tabId, p, reset)));
    const pt = await c.point();
    await ctl.request('browser_interact', { tab_id: tabId, viewport: c.source, simulate_human: true, action: 'click', x: Math.round(pt.x), y: Math.round(pt.y) });
    await sleep(SETTLE_MS);
    const observed = { portrait: (await paneState(ctl, tabId, 'portrait')) as PaneState, landscape: (await paneState(ctl, tabId, 'landscape')) as PaneState };
    const pass = (['portrait', 'landscape'] as const).every(
      (p) => JSON.stringify(observed[p].selected) === JSON.stringify(c.expect[p].selected) && observed[p].canvasClicks === c.expect[p].canvasClicks && observed[p].buttonClicks === c.expect[p].buttonClicks,
    );
    if (!pass) failures.push(c.name);
    results[c.name] = { pass, point: pt, expect: c.expect, ...observed };
  }
  fs.writeFileSync(path.join(out, 'mirror-canvas-overlay.json'), JSON.stringify(results, null, 2));
  console.log(JSON.stringify({ pass: failures.length === 0, failures }));
  process.exitCode = failures.length === 0 ? 0 : 1;
} finally {
  await session.close();
  server.stop(true);
}
