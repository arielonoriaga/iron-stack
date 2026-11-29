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

export async function captureViewport(wc: WebContents, rect: Rectangle | undefined, offscreen: boolean): Promise<NativeImage> {
  if (!rect) return wc.capturePage();
  if (!offscreen) return wc.capturePage(rect);
  const full = await wc.capturePage();
  const size = full.getSize();
  const viewWidth = Number(await wc.executeJavaScript('window.innerWidth', true).catch(() => size.width)) || size.width;
  return full.crop(cropRectForImage(rect, size, { width: viewWidth, height: size.height }));
}
