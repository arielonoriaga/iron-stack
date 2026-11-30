import type { WebContents } from 'electron';

export interface FrameInputTarget {
  sessionId: string;
  x: number;
  y: number;
}

export interface FrameSessionLookup {
  childSessionForTarget(wc: WebContents, targetId: string): string | undefined;
}

const crossOriginFrameAt = (x: number, y: number): string => `(() => {
  const el = document.elementFromPoint(${x}, ${y});
  if (!el || (el.tagName !== 'IFRAME' && el.tagName !== 'FRAME')) return null;
  let sameOrigin = false;
  try { sameOrigin = el.contentDocument !== null; } catch (e) { sameOrigin = false; }
  return sameOrigin ? null : el;
})()`;

const POINT_INSIDE_FRAME = `function (x, y) {
  const rect = this.getBoundingClientRect();
  const style = getComputedStyle(this);
  const sx = this.offsetWidth > 0 ? rect.width / this.offsetWidth : 1;
  const sy = this.offsetHeight > 0 ? rect.height / this.offsetHeight : 1;
  const left = rect.left + (this.clientLeft + parseFloat(style.paddingLeft || '0')) * sx;
  const top = rect.top + (this.clientTop + parseFloat(style.paddingTop || '0')) * sy;
  return { x: (x - left) / sx, y: (y - top) / sy };
}`;

async function send<R>(wc: WebContents, method: string, params: Record<string, unknown>): Promise<R> {
  return (await wc.debugger.sendCommand(method, params)) as R;
}

export async function resolveCrossOriginFrameTarget(
  wc: WebContents,
  sessions: FrameSessionLookup,
  cssX: number,
  cssY: number,
): Promise<FrameInputTarget | null> {
  if (wc.isDestroyed() || !wc.debugger.isAttached() || !Number.isFinite(cssX) || !Number.isFinite(cssY)) return null;
  const found = await send<{ result?: { objectId?: string } }>(wc, 'Runtime.evaluate', { expression: crossOriginFrameAt(cssX, cssY) });
  const frameElement = found.result?.objectId;
  if (!frameElement) return null;
  try {
    const [node, local] = await Promise.all([
      send<{ node?: { frameId?: string } }>(wc, 'DOM.describeNode', { objectId: frameElement }),
      send<{ result?: { value?: { x: number; y: number } } }>(wc, 'Runtime.callFunctionOn', {
        objectId: frameElement,
        functionDeclaration: POINT_INSIDE_FRAME,
        arguments: [{ value: cssX }, { value: cssY }],
        returnByValue: true,
      }),
    ]);
    const frameId = node.node?.frameId;
    const point = local.result?.value;
    const sessionId = frameId ? sessions.childSessionForTarget(wc, frameId) : undefined;
    return sessionId && point ? { sessionId, x: point.x, y: point.y } : null;
  } finally {
    await send(wc, 'Runtime.releaseObject', { objectId: frameElement }).catch(() => undefined);
  }
}
