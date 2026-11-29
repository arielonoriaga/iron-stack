import { describe, expect, test } from 'bun:test';
import { EventEmitter } from 'node:events';
import { captureViewport, type CapturePaintHold } from '../src/main/offscreen-capture';

class PaintingWebContents extends EventEmitter {
  invalidateCalls = 0;
  captures = 0;
  invalidate(): void {
    this.invalidateCalls += 1;
    queueMicrotask(() => this.emit('paint'));
  }
  capturePage() {
    this.captures += 1;
    return Promise.resolve({ getSize: () => ({ width: 10, height: 10 }) });
  }
  isDestroyed(): boolean {
    return false;
  }
}

function recordingHold(wasPaused: boolean): CapturePaintHold & { events: string[] } {
  const events: string[] = [];
  return {
    events,
    acquire: () => {
      events.push('acquire');
      return { wasPaused };
    },
    release: () => {
      events.push('release');
    },
  };
}

describe('captureViewport paint hold', () => {
  test('a paused pane is held, repainted once, captured, then released', async () => {
    const wc = new PaintingWebContents();
    const hold = recordingHold(true);
    await captureViewport(wc as never, undefined, true, hold);
    expect(hold.events).toEqual(['acquire', 'release']);
    expect(wc.invalidateCalls).toBe(1);
    expect(wc.captures).toBe(1);
  });

  test('an already painting pane is captured without waiting for a repaint', async () => {
    const wc = new PaintingWebContents();
    const hold = recordingHold(false);
    await captureViewport(wc as never, undefined, true, hold);
    expect(wc.invalidateCalls).toBe(0);
    expect(hold.events).toEqual(['acquire', 'release']);
  });

  test('the hold is released even when the capture fails', async () => {
    const wc = new PaintingWebContents();
    wc.capturePage = () => Promise.reject(new Error('gone'));
    const hold = recordingHold(true);
    await expect(captureViewport(wc as never, undefined, true, hold)).rejects.toThrow('gone');
    expect(hold.events).toEqual(['acquire', 'release']);
  });
});
