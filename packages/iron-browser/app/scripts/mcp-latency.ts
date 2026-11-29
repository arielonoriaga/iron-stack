import { spawn } from 'node:child_process';
import fs from 'node:fs';
import { createInterface } from 'node:readline';
import { launchElectronSession } from '../test/e2e/lib/electron-harness';

interface Args {
  mcp: string;
  appRoot?: string;
  out: string;
  calls: number;
  screenshots: number;
}

function parseArgs(argv: string[]): Args {
  const get = (flag: string) => {
    const i = argv.indexOf(flag);
    return i >= 0 ? argv[i + 1] : undefined;
  };
  const mcp = get('--mcp');
  const out = get('--out');
  if (!mcp || !out) {
    throw new Error('usage: bun scripts/mcp-latency.ts --mcp <iron-browser-mcp binary> --out <samples.json> [--app <app root>] [--calls 50] [--screenshots 5]');
  }
  return { mcp, out, appRoot: get('--app'), calls: Number(get('--calls') ?? 50), screenshots: Number(get('--screenshots') ?? 5) };
}

function percentile(sorted: number[], p: number): number {
  const rank = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[rank];
}

function summarize(samples: number[]) {
  const sorted = [...samples].sort((a, b) => a - b);
  const round = (n: number) => Math.round(n * 1000) / 1000;
  return {
    n: sorted.length,
    p50: round(percentile(sorted, 50)),
    p95: round(percentile(sorted, 95)),
    min: round(sorted[0]),
    max: round(sorted[sorted.length - 1]),
  };
}

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function assertImagesArePng(result: { content?: Array<{ type: string; data?: string }> }): void {
  for (const block of result.content ?? []) {
    if (block.type !== 'image') continue;
    const png = Buffer.from(block.data ?? '', 'base64');
    if (png.length < 24 || !png.subarray(0, 8).equals(PNG_SIGNATURE) || png.readUInt32BE(16) === 0) {
      throw new Error('image block is not a decodable PNG');
    }
  }
}

function startMcp(binary: string, socketPath: string) {
  const child = spawn(binary, ['--socket', socketPath], { stdio: ['pipe', 'pipe', 'inherit'], detached: true });
  const pending = new Map<number, (line: Record<string, unknown>) => void>();
  createInterface({ input: child.stdout! }).on('line', (line) => {
    const msg = JSON.parse(line) as { id: number };
    pending.get(msg.id)?.(msg);
    pending.delete(msg.id);
  });
  let nextId = 1;
  const request = (method: string, params: unknown) =>
    new Promise<Record<string, unknown>>((resolve) => {
      const id = nextId++;
      pending.set(id, resolve);
      child.stdin!.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    });
  const notify = (method: string) => child.stdin!.write(JSON.stringify({ jsonrpc: '2.0', method }) + '\n');
  const stop = () => {
    try {
      process.kill(-child.pid!, 'SIGKILL');
    } catch {
      child.kill('SIGKILL');
    }
  };
  return { request, notify, stop };
}

const args = parseArgs(process.argv.slice(2));
const page = Bun.serve({
  hostname: '127.0.0.1',
  port: 0,
  fetch: () => new Response('<!doctype html><title>latency</title><h1 style="color:#c00">latency probe</h1>', { headers: { 'content-type': 'text/html' } }),
});
const session = await launchElectronSession({
  appRoot: args.appRoot,
  initialUrl: 'http://127.0.0.1:' + page.port + '/',
  extraArgs: ['--ozone-platform=headless', '--ozone-override-screen-size=1480,920'],
  readyTimeoutMs: 30_000,
});
const mcp = startMcp(args.mcp, session.socketPath);
try {
  const init = await mcp.request('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'mcp-latency', version: '1' } });
  if (!init.result) throw new Error('initialize failed: ' + JSON.stringify(init));
  mcp.notify('notifications/initialized');

  const timeCall = async (method: string, params: unknown) => {
    const started = performance.now();
    const reply = await mcp.request(method, params);
    const elapsed = performance.now() - started;
    const result = reply.result as { isError?: boolean } | undefined;
    if (!result || result.isError) throw new Error(method + ' failed: ' + JSON.stringify(reply).slice(0, 600));
    assertImagesArePng(result);
    return elapsed;
  };
  const tool = (name: string, toolArgs: Record<string, unknown>) => () => timeCall('tools/call', { name, arguments: toolArgs });

  await tool('browser_wait_for', { selector: 'h1', timeout_ms: 10_000 })();
  const plan: Array<[string, () => Promise<number>, number]> = [
    ['tools/list', () => timeCall('tools/list', {}), args.calls],
    ['browser_tabs', tool('browser_tabs', {}), args.calls],
    ['browser_metrics', tool('browser_metrics', {}), args.calls],
    ['browser_eval', tool('browser_eval', { expression: '1+1' }), args.calls],
    ['browser_screenshot', tool('browser_screenshot', { target: 'portrait' }), args.screenshots],
    ['browser_screenshot exact_size', tool('browser_screenshot', { target: 'portrait', exact_size: true }), args.screenshots],
  ];
  const samples: Record<string, number[]> = {};
  for (const [name, run, count] of plan) {
    await run();
    samples[name] = [];
    for (let i = 0; i < count; i += 1) samples[name].push(await run());
  }
  const summary = Object.fromEntries(Object.entries(samples).map(([k, v]) => [k, summarize(v)]));
  fs.writeFileSync(args.out, JSON.stringify({ mcp: args.mcp, at: new Date().toISOString(), summary, samples }, null, 2));
  console.log(JSON.stringify(summary, null, 2));
} finally {
  mcp.stop();
  await session.close();
  page.stop(true);
}
