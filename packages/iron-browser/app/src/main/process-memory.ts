import { readFile } from 'node:fs/promises';
import type { MemorySource } from '../shared/types';

export interface SmapsRollup {
  pssKb: number;
  privateKb: number;
}

export interface ProcessMetricSample {
  pid: number;
  type: string;
  cpu: { percentCPUUsage: number };
  memory: { workingSetSize: number };
}

export interface ProcessUsage {
  cpu: number;
  memMb: number;
  privateMb: number | null;
}

export interface ProcessMemoryAccount {
  memorySource: MemorySource;
  byPid: Map<number, ProcessUsage>;
  gpuCpuPercent: number;
  gpuMemoryMb: number;
  totalMemoryMb: number;
  totalPrivateMb: number | null;
}

export type ReadText = (path: string) => Promise<string>;

export interface SmapsRollupReadings {
  rollups: Map<number, SmapsRollup>;
  exitedPids: Set<number>;
}

const EXITED_PROCESS_ERROR_CODES = new Set(['ENOENT', 'ESRCH']);

function isExitedProcessError(err: unknown): boolean {
  const code = err && typeof err === 'object' ? (err as { code?: unknown }).code : undefined;
  return typeof code === 'string' && EXITED_PROCESS_ERROR_CODES.has(code);
}

const PROC_FS_PLATFORM = 'linux';
const GPU_PROCESS_TYPE = 'GPU';
const ROLLUP_FIELD = /^(Pss|Private_Clean|Private_Dirty):\s+(\d+)\s+kB$/gm;

function round1(n: number): number {
  return Math.round(n * 10) / 10;
}

function kbToMb(kb: number): number {
  return round1(kb / 1024);
}

export function parseSmapsRollup(text: string): SmapsRollup | null {
  const kbByField = new Map<string, number>();
  for (const match of text.matchAll(ROLLUP_FIELD)) {
    kbByField.set(match[1]!, Number(match[2]));
  }
  const pssKb = kbByField.get('Pss');
  if (pssKb === undefined) return null;
  return {
    pssKb,
    privateKb: (kbByField.get('Private_Clean') ?? 0) + (kbByField.get('Private_Dirty') ?? 0),
  };
}

export async function readSmapsRollups(
  pids: readonly number[],
  readText: ReadText = (path) => readFile(path, 'utf8'),
  platform: string = process.platform,
): Promise<SmapsRollupReadings> {
  const readings: SmapsRollupReadings = { rollups: new Map(), exitedPids: new Set() };
  if (platform !== PROC_FS_PLATFORM) return readings;
  const uniquePids = new Set(pids.filter((pid) => Number.isInteger(pid) && pid > 0));
  await Promise.all(
    [...uniquePids].map(async (pid) => {
      try {
        const rollup = parseSmapsRollup(await readText(`/proc/${pid}/smaps_rollup`));
        if (rollup) readings.rollups.set(pid, rollup);
      } catch (err) {
        if (isExitedProcessError(err)) readings.exitedPids.add(pid);
      }
    }),
  );
  return readings;
}

export function accountProcessMemory(
  metrics: readonly ProcessMetricSample[],
  { rollups, exitedPids }: SmapsRollupReadings,
): ProcessMemoryAccount {
  const liveMetrics = metrics.filter((m) => !exitedPids.has(m.pid));
  const usesPss = liveMetrics.length > 0 && liveMetrics.every((m) => rollups.has(m.pid));
  const memorySource: MemorySource = usesPss ? 'pss' : 'workingSet';
  const byPid = new Map<number, ProcessUsage>();
  let gpuCpuPercent = 0;
  let gpuKb = 0;
  let totalKb = 0;
  let totalPrivateKb = 0;

  for (const m of liveMetrics) {
    const cpu = round1(m.cpu.percentCPUUsage);
    const rollup = usesPss ? rollups.get(m.pid) : undefined;
    const memKb = rollup ? rollup.pssKb : m.memory.workingSetSize;
    totalKb += memKb;
    totalPrivateKb += rollup?.privateKb ?? 0;
    byPid.set(m.pid, {
      cpu,
      memMb: kbToMb(memKb),
      privateMb: rollup ? kbToMb(rollup.privateKb) : null,
    });
    if (m.type === GPU_PROCESS_TYPE) {
      gpuCpuPercent = round1(gpuCpuPercent + cpu);
      gpuKb += memKb;
    }
  }

  return {
    memorySource,
    byPid,
    gpuCpuPercent,
    gpuMemoryMb: kbToMb(gpuKb),
    totalMemoryMb: kbToMb(totalKb),
    totalPrivateMb: usesPss ? kbToMb(totalPrivateKb) : null,
  };
}
