export interface ReplayEchoPoint {
  readonly x: number;
  readonly y: number;
}

export interface ReplayEchoSpec {
  readonly points?: readonly ReplayEchoPoint[];
  readonly keys?: readonly string[];
  readonly text?: string;
  readonly scroll?: boolean;
  readonly any?: boolean;
}

interface OpenReplay {
  readonly points: ReplayEchoPoint[];
  readonly keys: ReadonlySet<string>;
  readonly text: string;
  readonly scroll: boolean;
  readonly any: boolean;
}

export const REPLAY_ECHO_POINT_TOLERANCE_PX = 2;
const MAX_OPEN_REPLAYS = 64;
const MAX_POINTS_PER_REPLAY = 16;

const SPACE_KEY = { dom: ' ', relayed: 'Space' } as const;

export function normalizeReplayKey(key: string): string {
  return key === SPACE_KEY.dom ? SPACE_KEY.relayed : key;
}

function isFinitePoint(value: unknown): value is ReplayEchoPoint {
  if (!value || typeof value !== 'object') return false;
  const p = value as Record<string, unknown>;
  return typeof p.x === 'number' && Number.isFinite(p.x) && typeof p.y === 'number' && Number.isFinite(p.y);
}

export function parseReplayEchoSpec(raw: unknown): ReplayEchoSpec {
  if (!raw || typeof raw !== 'object') return {};
  const rec = raw as Record<string, unknown>;
  return {
    points: Array.isArray(rec.points) ? rec.points.filter(isFinitePoint).slice(0, MAX_POINTS_PER_REPLAY) : [],
    keys: Array.isArray(rec.keys) ? rec.keys.filter((k): k is string => typeof k === 'string') : [],
    text: typeof rec.text === 'string' ? rec.text : '',
    scroll: rec.scroll === true,
    any: rec.any === true,
  };
}

export class ReplayEchoExpectations {
  private readonly open = new Map<string, OpenReplay>();

  begin(token: string, spec: ReplayEchoSpec): void {
    if (this.open.size >= MAX_OPEN_REPLAYS && !this.open.has(token)) {
      const oldest = this.open.keys().next().value;
      if (oldest !== undefined) this.open.delete(oldest);
    }
    this.open.set(token, {
      points: (spec.points ?? []).slice(0, MAX_POINTS_PER_REPLAY),
      keys: new Set((spec.keys ?? []).map(normalizeReplayKey)),
      text: spec.text ?? '',
      scroll: spec.scroll === true,
      any: spec.any === true,
    });
  }

  addPoint(token: string, point: ReplayEchoPoint): void {
    const replay = this.open.get(token);
    if (!replay || replay.points.length >= MAX_POINTS_PER_REPLAY) return;
    replay.points.push(point);
  }

  end(token: string): void {
    this.open.delete(token);
  }

  openCount(): number {
    return this.open.size;
  }

  tokenForPointer(x: number, y: number): string | undefined {
    return this.find(
      (r) =>
        r.any ||
        r.points.some(
          (p) => Math.abs(p.x - x) <= REPLAY_ECHO_POINT_TOLERANCE_PX && Math.abs(p.y - y) <= REPLAY_ECHO_POINT_TOLERANCE_PX,
        ),
    );
  }

  tokenForKey(key: string): string | undefined {
    const normalized = normalizeReplayKey(key);
    return this.find((r) => r.any || r.keys.has(normalized));
  }

  tokenForText(data: string): string | undefined {
    return this.find((r) => r.any || (data.length > 0 && r.text.includes(data)));
  }

  tokenForScroll(): string | undefined {
    return this.find((r) => r.any || r.scroll);
  }

  private find(matches: (replay: OpenReplay) => boolean): string | undefined {
    for (const [token, replay] of this.open) if (matches(replay)) return token;
    return undefined;
  }
}
