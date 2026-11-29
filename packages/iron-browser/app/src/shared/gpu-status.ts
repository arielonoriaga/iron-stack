import { recordOf } from './perf-trace';
import type { GpuRendererKind, GpuStatusSummary } from './types';

const SOFTWARE_FEATURE_STATUSES = new Set(['disabled_software', 'unavailable_software']);
const SOFTWARE_GL_RENDERER = /swiftshader|llvmpipe|softpipe/i;
const PCI_VENDOR_NAMES = new Map<number, string>([
  [0x10de, 'NVIDIA'],
  [0x1002, 'AMD'],
  [0x8086, 'Intel'],
  [0x106b, 'Apple'],
]);

export const UNKNOWN_GPU_STATUS: GpuStatusSummary = { renderer: 'unknown', featureStatus: {} };


function nonEmptyString(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim().length > 0 ? value.trim() : undefined;
}

function stringEntries(value: unknown): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, status] of Object.entries(recordOf(value))) {
    if (typeof status === 'string') out[key] = status;
  }
  return out;
}

function activeDeviceVendor(devices: unknown): string | undefined {
  if (!Array.isArray(devices)) return undefined;
  const device = recordOf(devices.find((d) => recordOf(d).active === true) ?? devices[0]);
  const named = nonEmptyString(device.vendorString);
  if (named) return named;
  const vendorId = device.vendorId;
  if (typeof vendorId !== 'number' || !Number.isInteger(vendorId) || vendorId <= 0) return undefined;
  return PCI_VENDOR_NAMES.get(vendorId) ?? `0x${vendorId.toString(16).padStart(4, '0')}`;
}

function classifyRenderer(
  featureStatus: Record<string, string>,
  glRenderer: string | undefined,
  gpuInfoSettled: boolean,
): GpuRendererKind {
  if (glRenderer && SOFTWARE_GL_RENDERER.test(glRenderer)) return 'software';
  const compositing = featureStatus.gpu_compositing;
  if (!gpuInfoSettled || !compositing) return 'unknown';
  if (
    SOFTWARE_FEATURE_STATUSES.has(compositing) ||
    SOFTWARE_FEATURE_STATUSES.has(featureStatus.webgl ?? '')
  ) {
    return 'software';
  }
  if (compositing.startsWith('enabled')) return 'hardware';
  if (compositing.startsWith('disabled') || compositing.startsWith('unavailable')) return 'disabled';
  return 'unknown';
}

export function classifyGpuStatus(
  rawFeatureStatus: unknown,
  rawGpuInfo: unknown,
  gpuInfoSettled: boolean,
): GpuStatusSummary {
  const featureStatus = stringEntries(rawFeatureStatus);
  const info = recordOf(rawGpuInfo);
  const aux = recordOf(info.auxAttributes);
  const glRenderer = nonEmptyString(aux.glRenderer);
  const vendor = nonEmptyString(aux.glVendor) ?? activeDeviceVendor(info.gpuDevice);
  return {
    renderer: classifyRenderer(featureStatus, glRenderer, gpuInfoSettled),
    ...(glRenderer ? { glRenderer } : {}),
    ...(vendor ? { vendor } : {}),
    featureStatus,
  };
}

export function withObservedGlRenderer(
  status: GpuStatusSummary,
  observedGlRenderer: string | null | undefined,
): GpuStatusSummary {
  const glRenderer = nonEmptyString(observedGlRenderer);
  if (status.glRenderer || !glRenderer) return status;
  return {
    ...status,
    glRenderer,
    renderer: SOFTWARE_GL_RENDERER.test(glRenderer) ? 'software' : status.renderer,
  };
}
