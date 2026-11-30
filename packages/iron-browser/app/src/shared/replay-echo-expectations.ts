export interface ReplayEchoPoint {
  readonly x: number;
  readonly y: number;
}

export interface ReplayEchoSpec {
  readonly points?: readonly ReplayEchoPoint[];
  readonly keys?: readonly string[];
  readonly texts?: readonly string[];
  readonly scroll?: boolean;
  readonly any?: boolean;
  readonly scale?: number;
}

interface OpenReplay {
  readonly points: ReplayEchoPoint[];
  readonly keys: Set<string>;
  readonly texts: string[];
  readonly scroll: boolean;
  readonly any: boolean;
  readonly tolerancePx: number;
}

export const REPLAY_ECHO_POINT_TOLERANCE_PX = 2;
const DISPATCH_ROUNDING_DEVICE_PX = 0.5;
const MAX_OPEN_REPLAYS = 256;
const MAX_POINTS_PER_REPLAY = 16;
const MAX_TEXTS_PER_REPLAY = 4;
const SPACE_KEY = { dom: ' ', relayed: 'Space' } as const;
const MODIFIER_ORDER = ['alt', 'control', 'meta', 'shift'] as const;
const MODIFIER_ALIASES: Readonly<Record<string, (typeof MODIFIER_ORDER)[number]>> = {
  alt: 'alt',
  control: 'control',
  ctrl: 'control',
  meta: 'meta',
  command: 'meta',
  shift: 'shift',
};

export function normalizeReplayKey(key: string): string {
  return key === SPACE_KEY.dom ? SPACE_KEY.relayed : key;
}

export function replayKeyId(key: string, modifiers: readonly string[] = []): string {
  const held = new Set(modifiers.map((m) => MODIFIER_ALIASES[m.toLowerCase()]).filter(Boolean));
  return [...MODIFIER_ORDER.filter((m) => held.has(m)), normalizeReplayKey(key)].join('+');
}

export function replayPointTolerancePx(scale: number | undefined): number {
  if (scale === undefined || !Number.isFinite(scale) || scale <= 0) return REPLAY_ECHO_POINT_TOLERANCE_PX;
  return Math.max(REPLAY_ECHO_POINT_TOLERANCE_PX, DISPATCH_ROUNDING_DEVICE_PX / scale + 1);
}

function isFinitePoint(value: unknown): value is ReplayEchoPoint {
  if (!value || typeof value !== 'object') return false;
  const p = value as Record<string, unknown>;
  return typeof p.x === 'number' && Number.isFinite(p.x) && typeof p.y === 'number' && Number.isFinite(p.y);
}

const isString = (value: unknown): value is string => typeof value === 'string';

export function parseReplayEchoSpec(raw: unknown): ReplayEchoSpec {
  if (!raw || typeof raw !== 'object') return {};
  const rec = raw as Record<string, unknown>;
  return {
    points: Array.isArray(rec.points) ? rec.points.filter(isFinitePoint).slice(0, MAX_POINTS_PER_REPLAY) : [],
    keys: Array.isArray(rec.keys) ? rec.keys.filter(isString) : [],
    texts: Array.isArray(rec.texts) ? rec.texts.filter((t): t is string => isString(t) && t.length > 0).slice(0, MAX_TEXTS_PER_REPLAY) : [],
    scroll: rec.scroll === true,
    any: rec.any === true,
    ...(typeof rec.scale === 'number' && Number.isFinite(rec.scale) && rec.scale > 0 ? { scale: rec.scale } : {}),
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
      keys: new Set(spec.keys ?? []),
      texts: (spec.texts ?? []).slice(0, MAX_TEXTS_PER_REPLAY),
      scroll: spec.scroll === true,
      any: spec.any === true,
      tolerancePx: replayPointTolerancePx(spec.scale),
    });
  }

  addPoint(token: string, point: ReplayEchoPoint): void {
    const replay = this.open.get(token);
    if (!replay || replay.points.length >= MAX_POINTS_PER_REPLAY) return;
    replay.points.push(point);
  }

  addEchoes(token: string, echoes: { readonly keys: readonly string[]; readonly texts: readonly string[] }): void {
    const replay = this.open.get(token);
    if (!replay) return;
    for (const key of echoes.keys) replay.keys.add(key);
    replay.texts.push(...echoes.texts.slice(0, MAX_TEXTS_PER_REPLAY - replay.texts.length));
  }

  end(token: string): void {
    this.open.delete(token);
  }

  openCount(): number {
    return this.open.size;
  }

  tokenForPointer(x: number, y: number, releasesPoint = false): string | undefined {
    for (const [token, replay] of this.open) {
      if (replay.any) return token;
      const index = replay.points.findIndex(
        (p) => Math.abs(p.x - x) <= replay.tolerancePx && Math.abs(p.y - y) <= replay.tolerancePx,
      );
      if (index < 0) continue;
      if (releasesPoint) replay.points.splice(index, 1);
      return token;
    }
    return undefined;
  }

  tokenForKey(keyId: string): string | undefined {
    return this.find((r) => r.any || r.keys.has(keyId));
  }

  tokenForText(data: string): string | undefined {
    for (const [token, replay] of this.open) {
      if (replay.any) return token;
      const index = replay.texts.indexOf(data);
      if (index < 0) continue;
      replay.texts.splice(index, 1);
      return token;
    }
    return undefined;
  }

  tokenForScroll(): string | undefined {
    return this.find((r) => r.any || r.scroll);
  }

  private find(matches: (replay: OpenReplay) => boolean): string | undefined {
    for (const [token, replay] of this.open) if (matches(replay)) return token;
    return undefined;
  }
}
