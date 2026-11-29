import type { NativeImage, Rectangle, WebContents, WebPreferences } from 'electron';

export interface CropRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export function viewportWebPreferences(opts: {
  preload: string;
  partition: string | null | undefined;
  offscreen: boolean;
}): WebPreferences {
  return {
    preload: opts.preload,
    contextIsolation: true,
    nodeIntegration: false,
    sandbox: true,
    backgroundThrottling: false,
    ...(opts.offscreen ? { offscreen: true } : {}),
    ...(opts.partition ? { partition: opts.partition } : {}),
  };
}

export function clipUsesDevtools(hasClip: boolean, offscreen: boolean): boolean {
  return hasClip && !offscreen;
}

export function cropRectForImage(
  rect: CropRect,
  image: { width: number; height: number },
  view: { width: number; height: number },
): CropRect {
  const scale = view.width > 0 ? image.width / view.width : 1;
  const x = Math.max(0, Math.round(rect.x * scale));
  const y = Math.max(0, Math.round(rect.y * scale));
  return {
    x,
    y,
    width: Math.max(1, Math.min(image.width - x, Math.round(rect.width * scale))),
    height: Math.max(1, Math.min(image.height - y, Math.round(rect.height * scale))),
  };
}

const devtoolsPngBase64 = new WeakMap<Buffer, string>();

export function decodeDevtoolsPng(base64: string): Buffer {
  const png = Buffer.from(base64, 'base64');
  devtoolsPngBase64.set(png, base64);
  return png;
}

export function pngAsBase64(png: Buffer): string {
  return devtoolsPngBase64.get(png) ?? png.toString('base64');
}

const FRESH_FRAME_TIMEOUT_MS = 1000;

export interface CapturePaintHold {
  acquire(): { wasPaused: boolean };
  release(): void;
}

function nextPaint(wc: WebContents, timeoutMs: number): Promise<void> {
  return new Promise((resolve) => {
    const done = () => {
      clearTimeout(timer);
      wc.removeListener('paint', done);
      resolve();
    };
    const timer = setTimeout(done, timeoutMs);
    wc.once('paint', done);
    wc.invalidate();
  });
}

export async function captureViewport(
  wc: WebContents,
  rect: Rectangle | undefined,
  offscreen: boolean,
  paintHold?: CapturePaintHold,
): Promise<NativeImage> {
  if (!paintHold) return captureFrame(wc, rect, offscreen);
  const { wasPaused } = paintHold.acquire();
  try {
    if (wasPaused) await nextPaint(wc, FRESH_FRAME_TIMEOUT_MS);
    return await captureFrame(wc, rect, offscreen);
  } finally {
    paintHold.release();
  }
}

async function captureFrame(wc: WebContents, rect: Rectangle | undefined, offscreen: boolean): Promise<NativeImage> {
  if (!rect) return wc.capturePage();
  if (!offscreen) return wc.capturePage(rect);
  const full = await wc.capturePage();
  const size = full.getSize();
  const viewWidth = Number(await wc.executeJavaScript('window.innerWidth', true).catch(() => size.width)) || size.width;
  return full.crop(cropRectForImage(rect, size, { width: viewWidth, height: size.height }));
}
