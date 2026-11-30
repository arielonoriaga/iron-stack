import { VOLATILE_JSON_KEYS, VOLATILE_QUERY_KEYS } from './request-dedup-core';

export type LeafValue = string | number | boolean | null;

export interface StructuralIdentity {
  readonly shapeKey: string;
  readonly leaves: ReadonlyArray<LeafValue>;
  readonly leafNames: ReadonlyArray<string>;
  readonly gestureSeq: number | null;
}

export interface StructuralInput {
  scope: string;
  method: string;
  url: string;
  postData: string | undefined;
  formEncoded: boolean;
  gestureSeq: number | null;
}

export const MAX_STRUCTURAL_LEAVES = 256;
export const MAX_STRUCTURAL_DEPTH = 32;
export const VOLATILE_STRING_MIN_CHARS = 16;
export const VOLATILE_STRING_MIN_BITS_PER_CHAR = 3;
export const TIMESTAMP_TOLERANCE_MS = 10 * 60 * 1000;
export const MAX_STRUCTURAL_BODY_CHARS = 64 * 1024;
export const MIN_DIFFERING_POSITION_SHARE = 0.5;
const KNOWN_CLIENT_GENERATED_NAMES = new Set([
  ...VOLATILE_JSON_KEYS,
  ...VOLATILE_QUERY_KEYS,
  'nonce',
  'uuid',
  'rnd',
  'random',
  'cachebuster',
  'clientseq',
  'clientseqid',
  'seq',
]);
const IDENTITY_NAME = /(^id$|round|bet|wager|game|session|order|ticket|account|user|player|table|hand|seat|market|selection|event|transaction)/;
const MS_PER_SECOND = 1000;
const OPAQUE_TOKEN = /^[A-Za-z0-9+/_=.-]+$/;

class TooComplex extends Error {}

function typeTag(value: LeafValue): string {
  return value === null ? 'null' : typeof value;
}

function collectJsonLeaves(value: unknown, path: string, depth: number, out: Array<[string, LeafValue]>): void {
  if (depth > MAX_STRUCTURAL_DEPTH || out.length > MAX_STRUCTURAL_LEAVES) throw new TooComplex();
  if (Array.isArray(value)) {
    out.push([path + '[]#' + value.length, null]);
    value.forEach((item, index) => collectJsonLeaves(item, path + '[' + index + ']', depth + 1, out));
    return;
  }
  if (value !== null && typeof value === 'object') {
    for (const key of Object.keys(value as Record<string, unknown>).sort()) {
      collectJsonLeaves((value as Record<string, unknown>)[key], path + '.' + key, depth + 1, out);
    }
    return;
  }
  out.push([path, value as LeafValue]);
}

function bodyLeaves(postData: string | undefined, formEncoded: boolean): Array<[string, LeafValue]> {
  const body = (postData ?? '').trim();
  if (body.length > MAX_STRUCTURAL_BODY_CHARS) throw new TooComplex();
  const out: Array<[string, LeafValue]> = [];
  if (body.length === 0) return out;
  if (body.startsWith('{') || body.startsWith('[')) {
    try {
      collectJsonLeaves(JSON.parse(body), 'b', 0, out);
      return out;
    } catch (err) {
      if (err instanceof TooComplex) throw err;
    }
  }
  if (formEncoded) {
    const pairs = Array.from(new URLSearchParams(body));
    pairs.sort((x, y) => (x[0] === y[0] ? 0 : x[0] < y[0] ? -1 : 1));
    pairs.forEach(([key, value], index) => out.push(['f.' + key + '#' + index, value]));
    return out;
  }
  out.push(['raw', body]);
  return out;
}

export function structuralIdentityOf(input: StructuralInput): StructuralIdentity | null {
  let parsed: URL;
  try {
    parsed = new URL(input.url);
  } catch {
    return null;
  }
  const leaves: Array<[string, LeafValue]> = [];
  const query = Array.from(parsed.searchParams);
  query.sort((x, y) => (x[0] === y[0] ? 0 : x[0] < y[0] ? -1 : 1));
  query.forEach(([key, value], index) => leaves.push(['q.' + key + '#' + index, value]));
  try {
    leaves.push(...bodyLeaves(input.postData, input.formEncoded));
  } catch {
    return null;
  }
  if (leaves.length > MAX_STRUCTURAL_LEAVES) return null;
  const shape = leaves.map(([path, value]) => path + ':' + typeTag(value)).join(',');
  return {
    shapeKey: input.scope + ' ' + input.method.toUpperCase() + ' ' + parsed.origin + parsed.pathname + ' ' + shape,
    leaves: leaves.map(([, value]) => value),
    leafNames: leaves.map(([path]) => leafName(path)),
    gestureSeq: input.gestureSeq,
  };
}

function leafName(path: string): string {
  const last = path.split('.').pop() ?? '';
  return last.replace(/#\d+$/, '').replace(/\[\d*\].*$/, '').toLowerCase().replace(/[_-]/g, '');
}

function isIdentityName(name: string): boolean {
  return !KNOWN_CLIENT_GENERATED_NAMES.has(name) && IDENTITY_NAME.test(name);
}

function independentlyRandom(a: string, b: string): boolean {
  if (a.length !== b.length) return true;
  let differing = 0;
  for (let i = 0; i < a.length; i += 1) if (a[i] !== b[i]) differing += 1;
  return differing / a.length >= MIN_DIFFERING_POSITION_SHARE;
}

function differenceIsVolatile(name: string, leader: LeafValue, follower: LeafValue, sameGesture: boolean, nowMs: number): boolean {
  if (typeof leader === 'number' && typeof follower === 'number') {
    return looksLikeTimestamp(leader, nowMs) && looksLikeTimestamp(follower, nowMs);
  }
  if (typeof leader !== 'string' || typeof follower !== 'string' || isIdentityName(name)) return false;
  const bothRandom = isVolatileLooking(leader, nowMs) && isVolatileLooking(follower, nowMs) && independentlyRandom(leader, follower);
  return bothRandom || sameGesture;
}

function bitsPerChar(value: string): number {
  const counts = new Map<string, number>();
  for (const ch of value) counts.set(ch, (counts.get(ch) ?? 0) + 1);
  let bits = 0;
  for (const count of counts.values()) {
    const p = count / value.length;
    bits -= p * Math.log2(p);
  }
  return bits;
}

function looksLikeTimestamp(value: number, nowMs: number): boolean {
  return Math.abs(value - nowMs) <= TIMESTAMP_TOLERANCE_MS || Math.abs(value * MS_PER_SECOND - nowMs) <= TIMESTAMP_TOLERANCE_MS;
}

export function isVolatileLooking(value: LeafValue, nowMs: number): boolean {
  if (typeof value === 'number') return looksLikeTimestamp(value, nowMs);
  if (typeof value !== 'string') return false;
  return (
    value.length >= VOLATILE_STRING_MIN_CHARS &&
    OPAQUE_TOKEN.test(value) &&
    /[0-9]/.test(value) &&
    /[A-Za-z]/.test(value) &&
    bitsPerChar(value) >= VOLATILE_STRING_MIN_BITS_PER_CHAR
  );
}

export function structurallyCompatible(leader: StructuralIdentity, follower: StructuralIdentity, nowMs: number): boolean {
  if (leader.shapeKey !== follower.shapeKey) return false;
  const sameGesture = leader.gestureSeq !== null && leader.gestureSeq === follower.gestureSeq;
  return leader.leaves.every((value, index) => {
    const other = follower.leaves[index] ?? null;
    if (value === other) return true;
    return differenceIsVolatile(leader.leafNames[index] ?? '', value, other, sameGesture, nowMs);
  });
}
