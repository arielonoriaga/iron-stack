import { EventEmitter } from 'node:events';
import { describe, expect, mock, test } from 'bun:test';

const fakeIpcMain = new EventEmitter();
let appMetrics: Array<{
  pid: number;
  type: string;
  cpu: { percentCPUUsage: number };
  memory: { workingSetSize: number };
}> = [];

mock.module('electron', () => ({
  app: {
    getAppPath: () => '/app',
    getPath: () => '/tmp/iron-browser-test',
    setPath: () => {},
    getAppMetrics: () => appMetrics,
    commandLine: { appendSwitch: () => {} },
    whenReady: () => new Promise(() => {}),
    on: () => {},
    quit: () => {},
    exit: () => {},
  },
  BrowserWindow: class extends EventEmitter {},
  WebContentsView: class {},
  ipcMain: fakeIpcMain,
  clipboard: { writeText: () => {} },
  Menu: { buildFromTemplate: () => ({ popup: () => {} }) },
  screen: { getDisplayMatching: () => ({ scaleFactor: 1 }), getAllDisplays: () => [] },
  session: { defaultSession: {}, fromPartition: () => ({}) },
}));

const { parseSmapsRollup, readSmapsRollups, accountProcessMemory } = await import(
  '../src/main/process-memory'
);
const { classifyGpuStatus, withObservedGlRenderer } = await import('../src/shared/gpu-status');
const { TelemetryService, isTelemetryDemanded, isWindowAttended, gpuStatusSourceFor } = await import('../src/main/telemetry');
const { DebuggerCoordinator } = await import('../src/main/debugger-coordinator');

const SAMPLE_ROLLUP = `55d0c8a0e000-7ffd5a7f2000 ---p 00000000 00:00 0                          [rollup]
Rss:              204800 kB
Pss:              102400 kB
Pss_Dirty:         51200 kB
Pss_Anon:          40960 kB
Pss_File:          61440 kB
Pss_Shmem:             0 kB
Shared_Clean:     122880 kB
Shared_Dirty:      10240 kB
Private_Clean:     20480 kB
Private_Dirty:     51200 kB
Referenced:       204800 kB
Anonymous:         61440 kB
Swap:                  0 kB
SwapPss:               0 kB
Locked:                0 kB
`;

function metric(pid: number, type: string, workingSetKb: number, cpu = 0) {
  return { pid, type, cpu: { percentCPUUsage: cpu }, memory: { workingSetSize: workingSetKb } };
}

describe('smaps_rollup parsing', () => {
  test('reads Pss and sums Private_Clean + Private_Dirty, ignoring Pss_* subfields', () => {
    expect(parseSmapsRollup(SAMPLE_ROLLUP)).toEqual({ pssKb: 102400, privateKb: 71680 });
  });

  test('returns null when the Pss line is missing', () => {
    expect(parseSmapsRollup('Rss: 10 kB\nPss_Anon: 5 kB\n')).toBeNull();
    expect(parseSmapsRollup('')).toBeNull();
  });

  test('reads each distinct pid once, telling exited processes from unreadable ones', async () => {
    const paths: string[] = [];
    const fsError = (code: string) => Object.assign(new Error(code), { code });
    const readings = await readSmapsRollups(
      [10, 11, 12, 13, 14, 10, -1],
      async (path) => {
        paths.push(path);
        if (path.includes('/11/')) throw fsError('EACCES');
        if (path.includes('/12/')) throw fsError('ENOENT');
        if (path.includes('/13/')) throw fsError('ESRCH');
        if (path.includes('/14/')) return 'Rss: 1 kB\n';
        return SAMPLE_ROLLUP;
      },
      'linux',
    );
    expect(paths).toEqual([10, 11, 12, 13, 14].map((pid) => `/proc/${pid}/smaps_rollup`));
    expect([...readings.rollups.keys()]).toEqual([10]);
    expect([...readings.exitedPids].sort()).toEqual([12, 13]);
  });

  test('does not touch the filesystem off Linux', async () => {
    let reads = 0;
    const rollups = await readSmapsRollups([10], async () => {
      reads += 1;
      return SAMPLE_ROLLUP;
    }, 'darwin');
    expect(reads).toBe(0);
    expect(rollups.rollups.size).toBe(0);
    expect(rollups.exitedPids.size).toBe(0);
  });
});

describe('process memory accounting', () => {
  const metrics = [
    metric(1, 'Browser', 300_000, 1.25),
    metric(2, 'GPU', 400_000, 3.33),
    metric(3, 'Tab', 500_000, 7.5),
  ];

  test('uses PSS for every process when all rollups were read', () => {
    const rollups = new Map([
      [1, { pssKb: 102_400, privateKb: 51_200 }],
      [2, { pssKb: 204_800, privateKb: 102_400 }],
      [3, { pssKb: 153_600, privateKb: 76_800 }],
    ]);
    const account = accountProcessMemory(metrics, { rollups, exitedPids: new Set() });
    expect(account.memorySource).toBe('pss');
    expect(account.totalMemoryMb).toBe(450);
    expect(account.totalPrivateMb).toBe(225);
    expect(account.gpuMemoryMb).toBe(200);
    expect(account.gpuCpuPercent).toBe(3.3);
    expect(account.byPid.get(3)).toEqual({ cpu: 7.5, memMb: 150, privateMb: 75 });
  });

  test('keeps PSS and drops a process that exited between metrics and the rollup read', () => {
    const rollups = new Map([
      [1, { pssKb: 102_400, privateKb: 51_200 }],
      [2, { pssKb: 204_800, privateKb: 102_400 }],
    ]);
    const account = accountProcessMemory(metrics, { rollups, exitedPids: new Set([3]) });
    expect(account.memorySource).toBe('pss');
    expect(account.totalMemoryMb).toBe(300);
    expect(account.totalPrivateMb).toBe(150);
    expect(account.byPid.has(3)).toBe(false);
  });

  test('falls back to working set when every process has exited', () => {
    const account = accountProcessMemory(metrics, { rollups: new Map(), exitedPids: new Set([1, 2, 3]) });
    expect(account.memorySource).toBe('workingSet');
    expect(account.totalMemoryMb).toBe(0);
  });

  test('falls back to working set for all processes when a live rollup is unreadable', () => {
    const rollups = new Map([[1, { pssKb: 102_400, privateKb: 51_200 }]]);
    const account = accountProcessMemory(metrics, { rollups, exitedPids: new Set([2]) });
    expect(account.memorySource).toBe('workingSet');
    expect(account.totalMemoryMb).toBe(781.3);
    expect(account.byPid.has(2)).toBe(false);
    const allLive = accountProcessMemory(metrics, { rollups, exitedPids: new Set() });
    expect(allLive.memorySource).toBe('workingSet');
    expect(allLive.totalMemoryMb).toBe(1171.9);
    expect(allLive.totalPrivateMb).toBeNull();
    expect(allLive.byPid.get(1)).toEqual({ cpu: 1.3, memMb: 293, privateMb: null });
  });
});

describe('GPU renderer classification', () => {
  const hardwareStatus = { gpu_compositing: 'enabled', webgl: 'enabled', rasterization: 'enabled' };
  const nvidiaInfo = { auxAttributes: {}, gpuDevice: [{ active: true, vendorId: 0x10de, deviceId: 8714 }] };

  test('hardware when compositing is enabled, with the vendor resolved from the PCI id', () => {
    expect(classifyGpuStatus(hardwareStatus, nvidiaInfo, true)).toEqual({
      renderer: 'hardware',
      vendor: 'NVIDIA',
      featureStatus: hardwareStatus,
    });
  });

  test('software when compositing or webgl report a software fallback', () => {
    expect(
      classifyGpuStatus({ gpu_compositing: 'disabled_software', webgl: 'unavailable_software' }, {}, true)
        .renderer,
    ).toBe('software');
    expect(
      classifyGpuStatus({ gpu_compositing: 'enabled', webgl: 'unavailable_software' }, {}, true).renderer,
    ).toBe('software');
  });

  test('software when the GL renderer is SwiftShader, llvmpipe or softpipe', () => {
    for (const glRenderer of [
      'ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader driver)',
      'llvmpipe (LLVM 17.0.6, 256 bits)',
      'softpipe',
    ]) {
      const status = classifyGpuStatus(hardwareStatus, { auxAttributes: { glRenderer } }, true);
      expect(status.renderer).toBe('software');
      expect(status.glRenderer).toBe(glRenderer);
    }
  });

  test('disabled when compositing is switched off without a software fallback', () => {
    expect(classifyGpuStatus({ gpu_compositing: 'disabled_off' }, {}, true).renderer).toBe('disabled');
  });

  test('unknown before the first gpu-info-update, whose pre-init status always reads as software', () => {
    const preInit = { gpu_compositing: 'disabled_software', webgl: 'disabled_off' };
    expect(classifyGpuStatus(preInit, nvidiaInfo, false).renderer).toBe('unknown');
    expect(classifyGpuStatus({}, {}, true).renderer).toBe('unknown');
  });

  test('a SwiftShader WebGL renderer observed in a page overrides an enabled feature status', () => {
    const hardware = classifyGpuStatus({ gpu_compositing: 'enabled', webgl: 'enabled' }, {}, true);
    const observed = 'ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader driver)';
    expect(withObservedGlRenderer(hardware, observed)).toEqual({
      ...hardware,
      renderer: 'software',
      glRenderer: observed,
    });
    const nvidia = 'ANGLE (NVIDIA Corporation, NVIDIA GeForce RTX 3080/PCIe/SSE2, OpenGL 4.5.0)';
    expect(withObservedGlRenderer(hardware, nvidia).renderer).toBe('hardware');
    expect(withObservedGlRenderer(hardware, undefined)).toBe(hardware);
    const reported = { ...hardware, glRenderer: 'reported' };
    expect(withObservedGlRenderer(reported, observed)).toBe(reported);
  });

  test('drops non-string feature values and tolerates malformed GPU info', () => {
    expect(classifyGpuStatus({ webgl: 'enabled', bogus: 3 }, null, true)).toEqual({
      renderer: 'unknown',
      featureStatus: { webgl: 'enabled' },
    });
  });
});

describe('observer cost gating', () => {
  const idle = { windowFocused: false, traceActive: false, msSinceMetricsRead: null, metricsDemandMs: 30_000 };

  test('demand comes from focus, an active trace, or a recent metrics read', () => {
    expect(isTelemetryDemanded(idle)).toBe(false);
    expect(isTelemetryDemanded({ ...idle, windowFocused: true })).toBe(true);
    expect(isTelemetryDemanded({ ...idle, traceActive: true })).toBe(true);
    expect(isTelemetryDemanded({ ...idle, msSinceMetricsRead: 30_000 })).toBe(true);
    expect(isTelemetryDemanded({ ...idle, msSinceMetricsRead: 30_001 })).toBe(false);
  });

  test('a hidden or unfocused window is not attended; unknown window state keeps the old default', () => {
    expect(isWindowAttended({ isVisible: () => true, isFocused: () => true })).toBe(true);
    expect(isWindowAttended({ isVisible: () => false, isFocused: () => true })).toBe(false);
    expect(isWindowAttended({ isVisible: () => true, isFocused: () => false })).toBe(false);
    expect(isWindowAttended({})).toBe(true);
  });
});

describe('TelemetryService honesty wiring', () => {
  class FakeWc {
    readonly id = 4242;
    readonly sent: Array<[string, unknown]> = [];
    isDestroyed() {
      return false;
    }
    getOSProcessId() {
      return 3;
    }
    send(channel: string, payload: unknown) {
      this.sent.push([channel, payload]);
    }
  }

  function makeService(
    nowRef: { ms: number },
    traceActive: { on: boolean },
    wc: FakeWc,
    intervals = { activePollMs: 2000, blurPollMs: 5000 },
  ) {
    let notifyGpu: (settled: boolean) => void = () => {};
    const service = new TelemetryService(
      () => ({ tabId: 't', portraitWc: null, landscapeWc: wc as never }),
      (id) => id === wc.id,
      () => {},
      new DebuggerCoordinator(),
      {
        now: () => nowRef.ms,
        ...intervals,
        metricsDemandMs: 30_000,
        isTraceActive: () => traceActive.on,
        readProcessMemory: async (pids) => ({
          rollups: new Map(pids.map((pid) => [pid, { pssKb: 10_240 * pid, privateKb: 1024 * pid }])),
          exitedPids: new Set<number>(),
        }),
        gpuStatusSource: {
          read: async () => ({
            featureStatus: { gpu_compositing: 'enabled', webgl: 'enabled' },
            gpuInfo: { gpuDevice: [{ active: true, vendorId: 0x8086 }] },
          }),
          subscribe: (onChange) => {
            notifyGpu = onChange;
            return () => {};
          },
        },
      },
    );
    return { service, notifyGpu: (settled: boolean) => notifyGpu(settled) };
  }

  test('blurred polling stays at the idle rate until a trace or metrics read demands it', async () => {
    const nowRef = { ms: 100_000 };
    const trace = { on: false };
    const wc = new FakeWc();
    appMetrics = [];
    const { service } = makeService(nowRef, trace, wc);
    try {
      service.start();
      service.setThrottled(true);
      expect(service.getPollIntervalMs()).toBe(5000);
      expect(wc.sent.at(-1)).toEqual(['iron:raf-interval', 5000]);

      trace.on = true;
      service.refreshPollRate();
      expect(service.getPollIntervalMs()).toBe(2000);
      expect(wc.sent.at(-1)).toEqual(['iron:raf-interval', 2000]);
      trace.on = false;

      await service.sampleTargetOnce({ tabId: 't', portraitWc: null, landscapeWc: wc as never });
      nowRef.ms += 30_000;
      expect(service.getPollIntervalMs()).toBe(2000);
      nowRef.ms += 1;
      expect(service.getPollIntervalMs()).toBe(5000);
    } finally {
      service.dispose();
    }
  });

  test('its own poll loop never counts as demand, while a default sampleOnce read does', async () => {
    const nowRef = { ms: 100_000 };
    const wc = new FakeWc();
    appMetrics = [];
    const { service } = makeService(nowRef, { on: false }, wc, { activePollMs: 20, blurPollMs: 40 });
    try {
      service.start();
      service.setThrottled(true);
      await new Promise((r) => setTimeout(r, 150));
      expect(service.getPollIntervalMs()).toBe(40);

      await service.sampleOnce();
      expect(service.getPollIntervalMs()).toBe(20);
      expect(wc.sent.at(-1)).toEqual(['iron:raf-interval', 20]);
    } finally {
      service.dispose();
    }
  });

  test('snapshots carry PSS memory, its source and the settled GPU status', async () => {
    const nowRef = { ms: 100_000 };
    const wc = new FakeWc();
    appMetrics = [metric(1, 'Browser', 900_000), metric(2, 'GPU', 900_000), metric(3, 'Tab', 900_000)];
    const { service, notifyGpu } = makeService(nowRef, { on: false }, wc);
    try {
      service.start();
      notifyGpu(false);
      await Promise.resolve();
      await Promise.resolve();
      expect(service.getGpuStatus().renderer).toBe('unknown');

      notifyGpu(true);
      await Promise.resolve();
      await Promise.resolve();
      const snap = await service.sampleTargetOnce({ tabId: 't', portraitWc: null, landscapeWc: wc as never });
      expect(snap.memorySource).toBe('pss');
      expect(snap.totalMemoryMb).toBe(60);
      expect(snap.totalPrivateMb).toBe(6);
      expect(snap.gpuMemoryMb).toBe(20);
      expect(snap.landscape?.memoryMb).toBe(30);
      expect(snap.landscape?.privateMb).toBe(3);
      expect(snap.gpu).toEqual({
        renderer: 'hardware',
        vendor: 'Intel',
        featureStatus: { gpu_compositing: 'enabled', webgl: 'enabled' },
      });
    } finally {
      service.dispose();
      appMetrics = [];
    }
  });

  test('frame stats sampled at the idle rate outlive the default TTL by one idle burst', async () => {
    const nowRef = { ms: 100_000 };
    const wc = new FakeWc();
    const { service } = makeService(nowRef, { on: false }, wc);
    try {
      service.start();
      service.setThrottled(true);
      fakeIpcMain.emit('iron:raf-stats', { sender: { id: wc.id } }, {
        fps: 60,
        p95FrameMs: 16.5,
        jankCount: 0,
        recentFrameMs: [16],
      });
      nowRef.ms += 5500;
      expect((await service.sampleOnce()).landscape?.fps).toBe(60);
      nowRef.ms += 1000;
      expect((await service.sampleOnce()).landscape?.fps).toBe(0);
    } finally {
      service.dispose();
    }
  });
});

describe('electron GPU status source', () => {
  function fakeGpuApp(completeInfo: Promise<unknown>) {
    const listeners: Array<() => void> = [];
    return {
      listeners,
      getGPUFeatureStatus: () => ({ gpu_compositing: 'enabled', webgl: 'enabled' }),
      getGPUInfo: (infoType: 'basic' | 'complete') => (infoType === 'complete' ? completeInfo : Promise.resolve({})),
      whenReady: () => Promise.resolve(),
      on: (_event: 'gpu-info-update', listener: () => void) => {
        listeners.push(listener);
      },
      removeListener: (_event: 'gpu-info-update', listener: () => void) => {
        listeners.splice(listeners.indexOf(listener), 1);
      },
    };
  }

  test('settles from complete GPU info even when gpu-info-update fired before telemetry subscribed', async () => {
    const gpuApp = fakeGpuApp(Promise.resolve({}));
    const settledFlags: boolean[] = [];
    const unsubscribe = gpuStatusSourceFor(gpuApp).subscribe((settled) => settledFlags.push(settled));
    await new Promise((r) => setTimeout(r, 0));
    expect(settledFlags).toEqual([false, true]);
    unsubscribe();
    expect(gpuApp.listeners.length).toBe(0);
  });

  test('stays unsettled when complete GPU info fails, so the label remains unknown instead of guessing', async () => {
    const gpuApp = fakeGpuApp(Promise.reject(new Error('gpu process gone')));
    const settledFlags: boolean[] = [];
    gpuStatusSourceFor(gpuApp).subscribe((settled) => settledFlags.push(settled));
    await new Promise((r) => setTimeout(r, 0));
    expect(settledFlags).toEqual([false]);
  });
});
