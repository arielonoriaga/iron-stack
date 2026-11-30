import fs from 'node:fs';
import path from 'node:path';
import { launchElectronSession } from '../test/e2e/lib/electron-harness';
import type { ControlSocketClientApi } from '../test/e2e/lib/types';
import { evalPane, type HarnessPane as Pane, sleep } from './harness-pane-eval';

const PANE = { portrait: 'portrait', landscape: 'landscape' } as const satisfies Record<Pane, Pane>;
const PANES: readonly Pane[] = [PANE.portrait, PANE.landscape];
const PANES_READY_TIMEOUT_MS = 15_000;
const PANES_READY_POLL_MS = 150;
const LCG = { multiplier: 1664525, increment: 1013904223, modulus: 0x1_0000_0000 } as const;
const BUTTONS_PER_PANE = 4;
const STEP_KIND = { ownClick: 'ownClick', pairedClick: 'pairedClick', type: 'type', scroll: 'scroll' } as const;
const STEP_SHARE = { ownClick: 0.45, pairedClick: 0.2, type: 0.25 } as const;
const SCROLL_RATIO_TOLERANCE = 0.02;
const SPACER_HEIGHT_PX = 3000;
const MIN_GAP_MS = 20;
const MAX_GAP_MS = 120;
const SETTLE_MS = 3000;
const TYPED_ALPHABET = 'abcdefghijklmnopqrstuvwxyz';

const buttonId = (pane: Pane, i: number) => 'b_' + pane + '_' + i;
const otherPane = (pane: Pane): Pane => (pane === PANE.portrait ? PANE.landscape : PANE.portrait);

function parseArgs(argv: string[]) {
  const get = (flag: string) => {
    const i = argv.indexOf(flag);
    return i >= 0 ? argv[i + 1] : undefined;
  };
  const out = get('--out');
  if (!out) throw new Error('usage: bun scripts/mirror-input-fuzz.ts --out <dir> [--steps 1000] [--seed 1] [--concurrent] [--app <app root>]');
  return {
    out,
    steps: Number(get('--steps') ?? 1000),
    seed: Number(get('--seed') ?? 1),
    concurrent: argv.includes('--concurrent'),
    appRoot: get('--app'),
  };
}

function seededRandom(seed: number): () => number {
  let state = seed >>> 0 || 1;
  return () => {
    state = (state * LCG.multiplier + LCG.increment) >>> 0;
    return state / LCG.modulus;
  };
}

const FUZZ_PAGE =
  '<!doctype html><html><head><meta name="viewport" content="width=device-width"><style>' +
  'body{margin:8px;font:16px sans-serif}button{width:140px;height:44px;margin:6px}input{display:block;width:260px;height:32px;margin:8px 0}' +
  '</style></head><body>' +
  PANES.flatMap((p) => Array.from({ length: BUTTONS_PER_PANE }, (_, i) => '<button id="' + buttonId(p, i) + '">' + p + ' ' + i + '</button>')).join('') +
  PANES.map((p) => '<input id="t_' + p + '" autocomplete="off">').join('') +
  '<div style="height:' + SPACER_HEIGHT_PX + 'px"></div>' +
  '<script>window.__counts={};document.addEventListener("click",function(e){var id=e.target&&e.target.id;' +
  'if(id&&id.indexOf("b_")===0){window.__counts[id]=(window.__counts[id]||0)+1;}},true);window.__ready=true;</script></body></html>';

async function waitPanesReady(ctl: ControlSocketClientApi, tabId: string): Promise<boolean> {
  const deadline = Date.now() + PANES_READY_TIMEOUT_MS;
  while (Date.now() < deadline) {
    const ready = await Promise.all(PANES.map((p) => evalPane(ctl, tabId, p, 'window.__ready===true').catch(() => false)));
    if (ready.every((r) => r === true)) return true;
    await sleep(PANES_READY_POLL_MS);
  }
  return false;
}

interface PaneState {
  counts: Record<string, number>;
  typed: Record<Pane, string>;
  scrollRatio: number;
}

const args = parseArgs(process.argv.slice(2));
fs.mkdirSync(args.out, { recursive: true });
const random = seededRandom(args.seed);
const server = Bun.serve({ port: 0, fetch: () => new Response(FUZZ_PAGE, { headers: { 'content-type': 'text/html' } }) });
const session = await launchElectronSession({
  appRoot: args.appRoot,
  initialUrl: 'http://127.0.0.1:' + server.port + '/idle',
  extraArgs: ['--ozone-platform=headless', '--ozone-override-screen-size=1480,920'],
  readyTimeoutMs: 30_000,
});
try {
  const ctl = session.ctl;
  const opened = await ctl.request<{ tab: { id: string } | null }>('browser_open', { url: 'http://127.0.0.1:' + server.port + '/fuzz', mode: 'dual' });
  const tabId = opened.tab?.id;
  if (!tabId) throw new Error('browser_open returned no tab');
  await ctl.waitForTabReady(tabId, { timeoutMs: 15_000 });
  if (!(await waitPanesReady(ctl, tabId))) throw new Error('panes never became ready');

  const issuedClicks: Record<string, number> = {};
  const expectedTyped: Record<Pane, string> = { portrait: '', landscape: '' };
  const stepsByKind: Record<string, number> = {};
  let failedSteps = 0;
  const nextStep = (pane: Pane): Record<string, unknown> => {
    const roll = random();
    if (roll < STEP_SHARE.ownClick + STEP_SHARE.pairedClick) {
      const origin = roll < STEP_SHARE.ownClick ? pane : otherPane(pane);
      const id = buttonId(origin, Math.floor(random() * BUTTONS_PER_PANE));
      issuedClicks[id] = (issuedClicks[id] ?? 0) + 1;
      stepsByKind[origin === pane ? STEP_KIND.ownClick : STEP_KIND.pairedClick] = (stepsByKind[origin === pane ? STEP_KIND.ownClick : STEP_KIND.pairedClick] ?? 0) + 1;
      return { action: 'click', selector: '#' + id };
    }
    if (roll < STEP_SHARE.ownClick + STEP_SHARE.pairedClick + STEP_SHARE.type) {
      const ch = TYPED_ALPHABET[Math.floor(random() * TYPED_ALPHABET.length)]!;
      expectedTyped[pane] += ch;
      stepsByKind[STEP_KIND.type] = (stepsByKind[STEP_KIND.type] ?? 0) + 1;
      return { action: 'type', selector: '#t_' + pane, text: ch };
    }
    stepsByKind[STEP_KIND.scroll] = (stepsByKind[STEP_KIND.scroll] ?? 0) + 1;
    return { action: 'scroll', ratio_y: Math.round(random() * 100) / 100 };
  };
  const runStep = async (pane: Pane) => {
    const reply = await ctl
      .request<{ outcomes?: Record<string, { ok?: boolean }> }>('browser_interact', {
        tab_id: tabId,
        viewport: pane,
        simulate_human: true,
        ...nextStep(pane),
      })
      .catch(() => null);
    if (!reply?.outcomes?.[pane]?.ok) failedSteps += 1;
  };
  const startedAt = Date.now();
  for (let step = 0; step < args.steps; step += args.concurrent ? PANES.length : 1) {
    if (args.concurrent) await Promise.all(PANES.map(runStep));
    else await runStep(PANES[Math.floor(random() * PANES.length)]!);
    await sleep(MIN_GAP_MS + Math.floor(random() * (MAX_GAP_MS - MIN_GAP_MS)));
  }
  const driveMs = Date.now() - startedAt;
  await sleep(SETTLE_MS);

  const panes = {} as Record<Pane, PaneState>;
  for (const pane of PANES) {
    panes[pane] = (await evalPane(
      ctl,
      tabId,
      pane,
      '{counts:window.__counts,scrollRatio:window.scrollY/Math.max(1,document.documentElement.scrollHeight-innerHeight),' +
        'typed:{portrait:document.getElementById("t_portrait").value,landscape:document.getElementById("t_landscape").value}}',
    )) as PaneState;
  }
  let echoClicks = 0;
  let lostClicks = 0;
  let sourceDispatchLoss = 0;
  for (const [id, issued] of Object.entries(issuedClicks)) {
    const [atPortrait, atLandscape] = PANES.map((p) => panes[p].counts[id] ?? 0) as [number, number];
    echoClicks += Math.max(0, Math.max(atPortrait, atLandscape) - issued);
    lostClicks += Math.abs(atPortrait - atLandscape);
    sourceDispatchLoss += Math.max(0, issued - Math.max(atPortrait, atLandscape));
  }
  const typedMirrored = PANES.every((field) => panes.portrait.typed[field] === panes.landscape.typed[field]);
  const typedAtSourceExact = PANES.every((field) => panes[field].typed[field] === expectedTyped[field]);
  const scrollConverged = Math.abs(panes.portrait.scrollRatio - panes.landscape.scrollRatio) <= SCROLL_RATIO_TOLERANCE;
  const summary = {
    steps: args.steps,
    seed: args.seed,
    concurrent: args.concurrent,
    stepsByKind,
    failedSteps,
    driveMs,
    echoClicks,
    lostClicks,
    sourceDispatchLoss,
    typedMirrored,
    typedAtSourceExact,
    scrollConverged,
    scrollRatios: { portrait: panes.portrait.scrollRatio, landscape: panes.landscape.scrollRatio },
    pass: echoClicks === 0 && lostClicks === 0 && typedMirrored && scrollConverged,
  };
  fs.writeFileSync(
    path.join(args.out, 'fuzz-seed-' + args.seed + (args.concurrent ? '-concurrent' : '') + '.json'),
    JSON.stringify({ ...summary, issuedClicks, expectedTyped, panes }, null, 2),
  );
  console.log(JSON.stringify(summary));
} finally {
  await session.close();
  server.stop(true);
}
