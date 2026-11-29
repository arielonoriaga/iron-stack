import { mkdtempSync, readFileSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { spawn } from 'node:child_process';
import net from 'node:net';
import { resolve } from 'node:path';

interface ProcSample {
  pid: number;
  type: string;
  pssKb: number;
  privateKb: number;
  cpuTicks: number;
}

const CLK_TCK = 100;

function readProc(pid: number): { ppid: number; ticks: number; args: string[] } | null {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
    const args = readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').filter(Boolean);
    return { ppid: Number(fields[1]), ticks: Number(fields[11]) + Number(fields[12]), args };
  } catch {
    return null;
  }
}

function rollupKb(rollup: string, field: string): number {
  const match = new RegExp(`^${field}:\\s+(\\d+) kB`, 'm').exec(rollup);
  return match ? Number(match[1]) : 0;
}

function readMemoryKb(pid: number): { pssKb: number; privateKb: number } {
  try {
    const rollup = readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8');
    return { pssKb: rollupKb(rollup, 'Pss'), privateKb: rollupKb(rollup, 'Private_Clean') + rollupKb(rollup, 'Private_Dirty') };
  } catch {
    return { pssKb: 0, privateKb: 0 };
  }
}

function processType(args: string[]): string {
  const typeArg = args.find((a) => a.startsWith('--type='));
  if (!typeArg) return 'browser';
  const type = typeArg.slice('--type='.length);
  if (type !== 'utility') return type;
  const sub = args.find((a) => a.startsWith('--utility-sub-type='));
  return sub ? `utility:${sub.split('.').pop()}` : 'utility';
}

function processTree(rootPid: number): ProcSample[] {
  const all = new Map<number, { ppid: number; ticks: number; args: string[] }>();
  for (const entry of readdirSync('/proc')) {
    const pid = Number(entry);
    if (!Number.isInteger(pid)) continue;
    const info = readProc(pid);
    if (info) all.set(pid, info);
  }
  const members = new Set<number>([rootPid]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const [pid, info] of all) {
      if (!members.has(pid) && members.has(info.ppid)) {
        members.add(pid);
        grew = true;
      }
    }
  }
  const typeOf = (pid: number): string => {
    const info = all.get(pid)!;
    const own = processType(info.args);
    const parent = all.get(info.ppid);
    const forkedFromZygote = own === 'zygote' && parent !== undefined && processType(parent.args) === 'zygote';
    return forkedFromZygote ? 'renderer' : own;
  };
  return [...members]
    .filter((pid) => all.has(pid))
    .map((pid) => ({ pid, type: typeOf(pid), ...readMemoryKb(pid), cpuTicks: all.get(pid)!.ticks }));
}

function summarize(before: ProcSample[], after: ProcSample[], windowMs: number) {
  const ticksBefore = new Map(before.map((p) => [p.pid, p.cpuTicks]));
  const byType = new Map<string, { count: number; pssMb: number; privateMb: number; cpuPercent: number }>();
  for (const p of after) {
    const row = byType.get(p.type) ?? { count: 0, pssMb: 0, privateMb: 0, cpuPercent: 0 };
    const deltaTicks = p.cpuTicks - (ticksBefore.get(p.pid) ?? p.cpuTicks);
    row.count += 1;
    row.pssMb += p.pssKb / 1024;
    row.privateMb += p.privateKb / 1024;
    row.cpuPercent += (deltaTicks / CLK_TCK) * (1000 / windowMs) * 100;
    byType.set(p.type, row);
  }
  const rows = [...byType.entries()]
    .map(([type, r]) => ({
      type,
      count: r.count,
      pssMb: Math.round(r.pssMb * 10) / 10,
      privateMb: Math.round(r.privateMb * 10) / 10,
      cpuPercent: Math.round(r.cpuPercent * 10) / 10,
    }))
    .sort((a, b) => b.pssMb - a.pssMb);
  const total = rows.reduce(
    (acc, r) => ({
      count: acc.count + r.count,
      pssMb: Math.round((acc.pssMb + r.pssMb) * 10) / 10,
      privateMb: Math.round((acc.privateMb + r.privateMb) * 10) / 10,
      cpuPercent: Math.round((acc.cpuPercent + r.cpuPercent) * 10) / 10,
    }),
    { count: 0, pssMb: 0, privateMb: 0, cpuPercent: 0 },
  );
  return { rows, total };
}

const settleMs = Number(process.env.FOOTPRINT_SETTLE_MS ?? 8000);
const windowMs = Number(process.env.FOOTPRINT_WINDOW_MS ?? 5000);
const extraArgs = process.argv.slice(2);
const appDir = resolve(import.meta.dir, '..');
const electronBin = resolve(appDir, 'node_modules/electron/dist/electron');

const userDataDir = mkdtempSync(resolve(tmpdir(), 'iron-browser-footprint-'));
const child = spawn(electronBin, ['.', '--smoke', ...extraArgs], {
  cwd: appDir,
  stdio: ['ignore', 'pipe', 'pipe'],
  detached: true,
  env: { ...process.env, IRON_BROWSER_USER_DATA: userDataDir, IRON_BROWSER_SOCKET: resolve(userDataDir, 'ctl.sock') },
});
child.stdout.on('data', () => {});
let stderrTail = '';
child.stderr.on('data', (chunk: Buffer) => {
  stderrTail = (stderrTail + chunk.toString()).slice(-2000);
});
child.on('exit', (code, signal) => console.error(`footprint: electron exited early code=${code} signal=${signal}\n${stderrTail}`));

async function rpc(socketPath: string, method: string, params: Record<string, unknown>): Promise<unknown> {
  return new Promise((resolvePromise, reject) => {
    const sock = net.createConnection(socketPath);
    let buf = Buffer.alloc(0);
    sock.on('connect', () => {
      const body = Buffer.from(JSON.stringify({ id: 1, method, params }));
      const header = Buffer.alloc(4);
      header.writeUInt32LE(body.length, 0);
      sock.write(Buffer.concat([header, body]));
    });
    sock.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      if (buf.length < 4) return;
      const len = buf.readUInt32LE(0);
      if (buf.length < 4 + len) return;
      sock.end();
      resolvePromise(JSON.parse(buf.subarray(4, 4 + len).toString()));
    });
    sock.on('error', reject);
  });
}

const PAGES: Record<string, string> = {
  idle: '<!doctype html><h1>idle</h1>',
  canvas:
    '<!doctype html><canvas id=c width=800 height=600></canvas><script>const x=c.getContext("2d");let t=0;(function f(){t++;x.fillStyle="hsl("+t%360+",60%,50%)";x.fillRect(0,0,800,600);requestAnimationFrame(f)})()</script>',
  webgl:
    '<!doctype html><canvas id=c width=800 height=600></canvas><script>const g=c.getContext("webgl");let t=0;(function f(){t++;g.clearColor((t%120)/120,0.3,0.6,1);g.clear(g.COLOR_BUFFER_BIT);requestAnimationFrame(f)})()</script>',
};
const server = Bun.serve({
  port: 0,
  hostname: '127.0.0.1',
  fetch: (req) => new Response(PAGES[new URL(req.url).pathname.slice(1)] ?? 'not found', { headers: { 'content-type': 'text/html' } }),
});
const tabUrls = (process.env.FOOTPRINT_PAGES ?? '')
  .split(',')
  .filter(Boolean)
  .map((page) => `http://127.0.0.1:${server.port}/${page}`);
const socketPath = resolve(userDataDir, 'ctl.sock');
await Bun.sleep(3000);
for (const url of tabUrls) {
  await rpc(socketPath, 'browser_open', { url, mode: process.env.FOOTPRINT_MODE ?? 'dual' }).catch((err) => console.error('footprint: open failed', String(err)));
}

await Bun.sleep(settleMs);
const before = processTree(child.pid!);
await Bun.sleep(windowMs);
const after = processTree(child.pid!);
process.kill(-child.pid!, 'SIGKILL');
rmSync(userDataDir, { recursive: true, force: true });
server.stop(true);

console.log(JSON.stringify({ args: extraArgs, pages: process.env.FOOTPRINT_PAGES ?? '', mode: process.env.FOOTPRINT_MODE ?? 'dual', settleMs, windowMs, ...summarize(before, after, windowMs) }, null, 2));
process.exit(0);
