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
const TYPE_STEP_SHARE = 0.25;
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
  if (!out) throw new Error('usage: bun scripts/mirror-input-fuzz.ts --out <dir> [--steps 1000] [--seed 1] [--app <app root>]');
  return { out, steps: Number(get('--steps') ?? 1000), seed: Number(get('--seed') ?? 1), appRoot: get('--app') };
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

  const expectedCounts: Record<string, number> = {};
  const expectedTyped: Record<Pane, string> = { portrait: '', landscape: '' };
  const stepsByPane: Record<Pane, number> = { portrait: 0, landscape: 0 };
  let failedSteps = 0;
  const startedAt = Date.now();
  for (let step = 0; step < args.steps; step += 1) {
    const pane = PANES[Math.floor(random() * PANES.length)]!;
    stepsByPane[pane] += 1;
    const typeStep = random() < TYPE_STEP_SHARE;
    const request = typeStep
      ? (() => {
          const ch = TYPED_ALPHABET[Math.floor(random() * TYPED_ALPHABET.length)]!;
          expectedTyped[pane] += ch;
          return { action: 'type', selector: '#t_' + pane, text: ch };
        })()
      : (() => {
          const id = buttonId(pane, Math.floor(random() * BUTTONS_PER_PANE));
          expectedCounts[id] = (expectedCounts[id] ?? 0) + 1;
          return { action: 'click', selector: '#' + id };
        })();
    const reply = await ctl
      .request<{ outcomes?: Record<string, { ok?: boolean }> }>('browser_interact', { tab_id: tabId, viewport: pane, simulate_human: true, ...request })
      .catch(() => null);
    if (!reply?.outcomes?.[pane]?.ok) failedSteps += 1;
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
      '{counts:window.__counts,typed:{portrait:document.getElementById("t_portrait").value,landscape:document.getElementById("t_landscape").value}}',
    )) as PaneState;
  }
  const perOrigin = Object.fromEntries(
    PANES.map((origin) => {
      const target = otherPane(origin);
      let echoClicks = 0;
      let lostClicks = 0;
      let sourceDispatchLoss = 0;
      for (let i = 0; i < BUTTONS_PER_PANE; i += 1) {
        const id = buttonId(origin, i);
        const expected = expectedCounts[id] ?? 0;
        const atSource = panes[origin].counts[id] ?? 0;
        const atTarget = panes[target].counts[id] ?? 0;
        echoClicks += Math.max(0, atSource - expected) + Math.max(0, atTarget - atSource);
        lostClicks += Math.max(0, atSource - atTarget);
        sourceDispatchLoss += Math.max(0, expected - atSource);
      }
      const typedMirrored = panes[origin].typed[origin] === panes[target].typed[origin];
      const typedAtSourceExact = panes[origin].typed[origin] === expectedTyped[origin];
      return [origin, { echoClicks, lostClicks, sourceDispatchLoss, typedMirrored, typedAtSourceExact }];
    }),
  );
  const summary = {
    steps: args.steps,
    seed: args.seed,
    stepsByPane,
    failedSteps,
    driveMs,
    expectedCounts,
    expectedTyped,
    perOrigin,
    pass: PANES.every((p) => perOrigin[p]!.echoClicks === 0 && perOrigin[p]!.lostClicks === 0 && perOrigin[p]!.typedMirrored),
  };
  fs.writeFileSync(path.join(args.out, 'fuzz-seed-' + args.seed + '.json'), JSON.stringify({ ...summary, panes }, null, 2));
  console.log(JSON.stringify(summary));
} finally {
  await session.close();
  server.stop(true);
}
