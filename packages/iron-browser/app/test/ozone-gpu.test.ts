import { describe, expect, test } from 'bun:test';
import { isHardwareGpuRequested, resolveOzoneSwitchConfig } from '../src/main/ozone';

describe('headless hardware GPU opt-in', () => {
  test('headless without --gpu keeps the software default and a single enable-features switch', () => {
    const cfg = resolveOzoneSwitchConfig(['electron', '.', '--smoke'], {}, true);
    expect(cfg.hardwareGpuRequested).toBe(false);
    expect(cfg.switches.some(([k]) => k === 'use-angle')).toBe(false);
    expect(cfg.switches.filter(([k]) => k === 'enable-features')).toEqual([['enable-features', 'UseOzonePlatform']]);
  });

  test('headless with --gpu selects ANGLE Vulkan without the Vulkan compositor features that disable WebGL headless', () => {
    const cfg = resolveOzoneSwitchConfig(['electron', '.', '--smoke', '--gpu'], {}, true);
    expect(cfg.hardwareGpuRequested).toBe(true);
    expect(cfg.switches).toContainEqual(['use-angle', 'vulkan']);
    expect(cfg.switches).toContainEqual(['ignore-gpu-blocklist']);
    expect(cfg.switches.filter(([k]) => k === 'enable-features')).toEqual([['enable-features', 'UseOzonePlatform']]);
  });

  test('IRON_BROWSER_GPU=1 requests hardware GPU like --gpu', () => {
    expect(isHardwareGpuRequested(['electron', '.'], { IRON_BROWSER_GPU: '1' })).toBe(true);
    expect(isHardwareGpuRequested(['electron', '.'], { IRON_BROWSER_GPU: '0' })).toBe(false);
  });

  test('a visible display session ignores --gpu because the window compositor already uses the hardware GPU', () => {
    const cfg = resolveOzoneSwitchConfig(['electron', '.', '--gpu'], { WAYLAND_DISPLAY: 'wayland-1' }, false);
    expect(cfg.switches.some(([k]) => k === 'use-angle')).toBe(false);
    expect(cfg.switches).toContainEqual(['enable-features', 'UseOzonePlatform,WaylandWindowDecorations']);
  });
});
