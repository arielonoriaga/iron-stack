import type { SlotClock, SlotTimer } from '../src/main/request-dedup';

export class ManualSlotClock implements SlotClock {
  private current = 1_000_000;
  private readonly pending = new Map<number, { at: number; fn: () => void }>();
  private nextId = 1;

  now(): number {
    return this.current;
  }

  schedule(fn: () => void, ms: number): SlotTimer {
    const id = this.nextId++;
    this.pending.set(id, { at: this.current + ms, fn });
    return id;
  }

  cancel(timer: SlotTimer): void {
    this.pending.delete(timer as number);
  }

  advance(ms: number): void {
    this.current += ms;
    const due = [...this.pending.entries()].filter(([, t]) => t.at <= this.current).sort((a, b) => a[1].at - b[1].at);
    for (const [id, timer] of due) {
      this.pending.delete(id);
      timer.fn();
    }
  }
}
