import {
  normalizeRequestForDedup,
  sha256Hex,
  type HeaderMapInput,
} from './request-dedup-core';
import { canonicalizeWsOutboundPayload } from './ws-sse-mux-core';

export type EffectPane = 'portrait' | 'landscape';
export type EffectTargetType =
  | 'page'
  | 'iframe'
  | 'worker'
  | 'service_worker'
  | 'shared_worker'
  | 'other';
export type EffectKind = 'http' | 'ws_frame';
export type EffectEntryPane = EffectPane | 'shared';

export const EFFECT_PANE = {
  landscape: 'landscape',
  portrait: 'portrait',
  shared: 'shared',
} as const satisfies Record<EffectEntryPane, EffectEntryPane>;

const CDP_RESOURCE_TYPE = { ping: 'Ping' } as const;
const URL_ORIGIN = { opaque: 'null' } as const;

export const SHARED_TARGET_TYPES: ReadonlySet<EffectTargetType> = new Set(['service_worker', 'shared_worker']);

export const DEFAULT_MAX_ENTRIES_PER_TAB = 1024;
export const MAX_ORDINAL_KEYS_PER_TAB = 4096;
export const MAX_PENDING_SATISFIED_REFS = 256;
export const MAX_EFFECT_URL_CHARS = 2048;
export const MAX_CANONICAL_KEY_CHARS = 512;

const SAFE_METHODS = new Set(['GET', 'HEAD', 'OPTIONS']);
const KNOWN_TARGET_TYPES = new Set<EffectTargetType>([
  'page',
  'iframe',
  'worker',
  'service_worker',
  'shared_worker',
]);

export interface EffectEntry {
  readonly tabId: string;
  readonly pane: EffectEntryPane;
  readonly targetType: EffectTargetType;
  readonly kind: EffectKind;
  readonly method: string;
  readonly url: string;
  readonly resourceType: string;
  readonly canonicalKey: string;
  readonly ordinal: number;
  readonly gestureSeq: number | null;
  readonly tsMs: number;
  readonly satisfiedByDedup: boolean;
  readonly blockedByPolicy: boolean;
}

export type PublicEffectEntry = Omit<EffectEntry, 'canonicalKey'> & { readonly keyId: string };

export const EFFECT_KEY_DIGEST_HEX_CHARS = 12;

export function opaqueEffectKeyId(entry: Pick<EffectEntry, 'method' | 'url' | 'canonicalKey'>): string {
  return `${entry.method} ${entry.url}#${sha256Hex(entry.canonicalKey).slice(0, EFFECT_KEY_DIGEST_HEX_CHARS)}`;
}

export function toPublicEffectEntry(entry: EffectEntry): PublicEffectEntry {
  const { canonicalKey: _secretBearingKey, ...rest } = entry;
  return { ...rest, keyId: opaqueEffectKeyId(entry) };
}

export type EffectObservation = Omit<EffectEntry, 'ordinal' | 'satisfiedByDedup' | 'blockedByPolicy'> & {
  readonly requestRef?: string;
};

export function toEffectTargetType(cdpType: unknown): EffectTargetType {
  return typeof cdpType === 'string' && KNOWN_TARGET_TYPES.has(cdpType as EffectTargetType)
    ? (cdpType as EffectTargetType)
    : 'other';
}

export function isUpstreamHttpEffect(method: string, resourceType: string): boolean {
  const upper = (method || 'GET').toUpperCase();
  if (!SAFE_METHODS.has(upper)) return true;
  return resourceType === CDP_RESOURCE_TYPE.ping;
}

export function effectUrlOriginPath(rawUrl: string): string {
  try {
    const parsed = new URL(rawUrl);
    const base = parsed.origin === URL_ORIGIN.opaque ? parsed.protocol : `${parsed.origin}${parsed.pathname}`;
    return base.slice(0, MAX_EFFECT_URL_CHARS);
  } catch {
    return '';
  }
}

function boundKey(key: string): string {
  if (key.length <= MAX_CANONICAL_KEY_CHARS) return key;
  return `${key.slice(0, MAX_CANONICAL_KEY_CHARS - 72)}…sha256:${sha256Hex(key)}`;
}

export function httpEffectKeyFromDedupIdentity(dedupIdentityKey: string): string {
  return boundKey(`http:${dedupIdentityKey}`);
}

export function httpEffectCanonicalKey(input: {
  method: string;
  url: string;
  resourceType: string;
  postData?: string;
  hasPostData?: boolean;
  requestHeaders?: HeaderMapInput;
}): string {
  const normalized = normalizeRequestForDedup({
    method: input.method,
    url: input.url,
    resourceType: input.resourceType,
    postData: input.postData,
    hasPostData: input.hasPostData,
    requestHeaders: input.requestHeaders,
  });
  if (normalized.eligible) return httpEffectKeyFromDedupIdentity(normalized.key);
  return boundKey(`raw:${(input.method || 'GET').toUpperCase()} ${effectUrlOriginPath(input.url)}`);
}

export function wsFrameCanonicalKey(url: string, payload: string): string {
  const canonical = canonicalizeWsOutboundPayload(payload) ?? `oversize:${payload.length}`;
  return boundKey(`ws:${effectUrlOriginPath(url)}#${canonical}`);
}

interface TabLedger {
  entries: EffectEntry[];
  refByEntry: Map<EffectEntry, string>;
  entryByRef: Map<string, EffectEntry>;
  ordinals: Map<string, number>;
  dropped: number;
}

function replaceEntry(ledger: TabLedger, previous: EffectEntry, next: EffectEntry, requestRef: string): void {
  const at = ledger.entries.lastIndexOf(previous);
  if (at !== -1) ledger.entries[at] = next;
  ledger.refByEntry.delete(previous);
  ledger.refByEntry.set(next, requestRef);
  ledger.entryByRef.set(requestRef, next);
}

export interface EffectTabSnapshot {
  readonly tabId: string;
  readonly entries: readonly EffectEntry[];
  readonly dropped: number;
}

export class EffectLedgerStore {
  private readonly tabs = new Map<string, TabLedger>();
  private readonly expectedKeyByPendingSatisfiedRef = new Map<string, string | undefined>();
  private readonly pendingBlockedRefs = new Set<string>();
  private keyMismatchesWithDedup = 0;

  constructor(private readonly maxEntriesPerTab = DEFAULT_MAX_ENTRIES_PER_TAB) {}

  private tabLedger(tabId: string): TabLedger {
    let ledger = this.tabs.get(tabId);
    if (!ledger) {
      ledger = { entries: [], refByEntry: new Map(), entryByRef: new Map(), ordinals: new Map(), dropped: 0 };
      this.tabs.set(tabId, ledger);
    }
    return ledger;
  }

  private nextOrdinal(ledger: TabLedger, pane: EffectEntryPane, canonicalKey: string): number {
    const ordinalKey = `${pane}\u0000${canonicalKey}`;
    const ordinal = (ledger.ordinals.get(ordinalKey) ?? 0) + 1;
    ledger.ordinals.delete(ordinalKey);
    ledger.ordinals.set(ordinalKey, ordinal);
    if (ledger.ordinals.size > MAX_ORDINAL_KEYS_PER_TAB) {
      const oldest = ledger.ordinals.keys().next().value;
      if (oldest !== undefined) ledger.ordinals.delete(oldest);
    }
    return ordinal;
  }

  record(observation: EffectObservation): EffectEntry {
    const { requestRef, ...fields } = observation;
    const ledger = this.tabLedger(fields.tabId);
    const satisfiedByDedup =
      requestRef !== undefined && this.expectedKeyByPendingSatisfiedRef.has(requestRef);
    if (satisfiedByDedup) {
      this.countKeyMismatch(this.expectedKeyByPendingSatisfiedRef.get(requestRef!), fields.canonicalKey);
      this.expectedKeyByPendingSatisfiedRef.delete(requestRef!);
    }
    const blockedByPolicy = requestRef !== undefined && this.pendingBlockedRefs.delete(requestRef);
    const entry: EffectEntry = Object.freeze({
      ...fields,
      ordinal: this.nextOrdinal(ledger, fields.pane, fields.canonicalKey),
      satisfiedByDedup,
      blockedByPolicy,
    });
    ledger.entries.push(entry);
    if (requestRef !== undefined) {
      ledger.refByEntry.set(entry, requestRef);
      ledger.entryByRef.set(requestRef, entry);
    }
    while (ledger.entries.length > this.maxEntriesPerTab) {
      const evicted = ledger.entries.shift()!;
      ledger.dropped += 1;
      const ref = ledger.refByEntry.get(evicted);
      if (ref !== undefined) {
        ledger.refByEntry.delete(evicted);
        if (ledger.entryByRef.get(ref) === evicted) ledger.entryByRef.delete(ref);
      }
    }
    return entry;
  }

  get dedupKeyMismatches(): number {
    return this.keyMismatchesWithDedup;
  }

  private countKeyMismatch(expectedKey: string | undefined, actualKey: string): void {
    if (expectedKey !== undefined && expectedKey !== actualKey) this.keyMismatchesWithDedup += 1;
  }

  discardServedWithoutUpstream(requestRef: string): boolean {
    for (const ledger of this.tabs.values()) {
      const entry = ledger.entryByRef.get(requestRef);
      if (!entry) continue;
      const at = ledger.entries.lastIndexOf(entry);
      if (at !== -1) ledger.entries.splice(at, 1);
      ledger.entryByRef.delete(requestRef);
      ledger.refByEntry.delete(entry);
      return true;
    }
    return false;
  }

  markSatisfied(requestRef: string, expectedCanonicalKey?: string): boolean {
    for (const ledger of this.tabs.values()) {
      const entry = ledger.entryByRef.get(requestRef);
      if (!entry) continue;
      if (entry.satisfiedByDedup) return true;
      this.countKeyMismatch(expectedCanonicalKey, entry.canonicalKey);
      replaceEntry(ledger, entry, Object.freeze({ ...entry, satisfiedByDedup: true }), requestRef);
      return true;
    }
    this.expectedKeyByPendingSatisfiedRef.set(requestRef, expectedCanonicalKey);
    if (this.expectedKeyByPendingSatisfiedRef.size > MAX_PENDING_SATISFIED_REFS) {
      const oldest = this.expectedKeyByPendingSatisfiedRef.keys().next().value;
      if (oldest !== undefined) this.expectedKeyByPendingSatisfiedRef.delete(oldest);
    }
    return false;
  }

  markBlockedByPolicy(requestRef: string): boolean {
    for (const ledger of this.tabs.values()) {
      const entry = ledger.entryByRef.get(requestRef);
      if (!entry) continue;
      if (!entry.blockedByPolicy) {
        replaceEntry(ledger, entry, Object.freeze({ ...entry, blockedByPolicy: true }), requestRef);
      }
      return true;
    }
    this.pendingBlockedRefs.add(requestRef);
    if (this.pendingBlockedRefs.size > MAX_PENDING_SATISFIED_REFS) {
      const oldest = this.pendingBlockedRefs.values().next().value;
      if (oldest !== undefined) this.pendingBlockedRefs.delete(oldest);
    }
    return false;
  }

  resetTab(tabId: string): void {
    this.tabs.delete(tabId);
  }

  resetAll(): void {
    this.tabs.clear();
    this.expectedKeyByPendingSatisfiedRef.clear();
    this.pendingBlockedRefs.clear();
  }

  tabIds(): string[] {
    return Array.from(this.tabs.keys());
  }

  snapshot(tabId: string): EffectTabSnapshot {
    const ledger = this.tabs.get(tabId);
    return { tabId, entries: ledger ? [...ledger.entries] : [], dropped: ledger?.dropped ?? 0 };
  }
}

export interface EffectCounts {
  readonly landscapeUpstream: number;
  readonly portraitUpstream: number;
  readonly sharedUpstream: number;
  readonly satisfiedByDedup: number;
  readonly blockedByPolicy: number;
  readonly duplicateUpstream: number;
}

export interface EffectKeySummary extends EffectCounts {
  readonly keyId: string;
  readonly kind: EffectKind;
  readonly method: string;
  readonly url: string;
}

export interface EffectEndpointSummary {
  readonly endpoint: string;
  readonly landscapeUpstream: number;
  readonly portraitUpstream: number;
  readonly sharedUpstream: number;
  readonly endpointDuplicates: number;
}

export interface EffectTabSummary {
  readonly tabId: string;
  readonly keys: readonly EffectKeySummary[];
  readonly endpoints: readonly EffectEndpointSummary[];
  readonly totals: EffectCounts & {
    readonly endpointDuplicates: number;
    readonly entries: number;
    readonly distinctKeys: number;
    readonly dropped: number;
  };
  readonly byTargetType: Readonly<Partial<Record<EffectTargetType, EffectCounts>>>;
}

export function duplicateUpstreamCount(landscapeUpstream: number, portraitUpstream: number): number {
  return Math.max(0, landscapeUpstream + portraitUpstream - Math.max(landscapeUpstream, portraitUpstream));
}

export function sharedTargetDuplicateCount(sharedUpstream: number, gestureKnown: boolean): number {
  return gestureKnown ? Math.max(0, sharedUpstream - 1) : 0;
}

interface MutableCounts {
  landscapeUpstream: number;
  portraitUpstream: number;
  sharedUpstream: number;
  satisfiedByDedup: number;
  blockedByPolicy: number;
}

function emptyCounts(): MutableCounts {
  return { landscapeUpstream: 0, portraitUpstream: 0, sharedUpstream: 0, satisfiedByDedup: 0, blockedByPolicy: 0 };
}

function tally<K>(groups: Map<K, MutableCounts>, groupKey: K, entry: EffectEntry): void {
  let counts = groups.get(groupKey);
  if (!counts) {
    counts = emptyCounts();
    groups.set(groupKey, counts);
  }
  if (entry.blockedByPolicy) counts.blockedByPolicy += 1;
  else if (entry.satisfiedByDedup) counts.satisfiedByDedup += 1;
  else if (entry.pane === EFFECT_PANE.landscape) counts.landscapeUpstream += 1;
  else if (entry.pane === EFFECT_PANE.portrait) counts.portraitUpstream += 1;
  else counts.sharedUpstream += 1;
}

function withDuplicates(c: MutableCounts): EffectCounts {
  return { ...c, duplicateUpstream: duplicateUpstreamCount(c.landscapeUpstream, c.portraitUpstream) };
}

function sumCounts(groups: Iterable<MutableCounts>): EffectCounts {
  const total = { ...emptyCounts(), duplicateUpstream: 0 };
  for (const c of groups) {
    total.landscapeUpstream += c.landscapeUpstream;
    total.portraitUpstream += c.portraitUpstream;
    total.sharedUpstream += c.sharedUpstream;
    total.satisfiedByDedup += c.satisfiedByDedup;
    total.blockedByPolicy += c.blockedByPolicy;
    total.duplicateUpstream += duplicateUpstreamCount(c.landscapeUpstream, c.portraitUpstream);
  }
  return total;
}

export function effectEndpoint(entry: Pick<EffectEntry, 'method' | 'url'>): string {
  return `${entry.method} ${entry.url}`;
}

const NO_GESTURE = 'none';

function summarizeEndpoints(entries: readonly EffectEntry[]): EffectEndpointSummary[] {
  const groupsByEndpoint = new Map<string, Map<string, MutableCounts>>();
  for (const entry of entries) {
    const endpoint = effectEndpoint(entry);
    let groups = groupsByEndpoint.get(endpoint);
    if (!groups) {
      groups = new Map();
      groupsByEndpoint.set(endpoint, groups);
    }
    tally(groups, entry.gestureSeq === null ? `${NO_GESTURE}\u0000${entry.canonicalKey}` : String(entry.gestureSeq), entry);
  }
  const out: EffectEndpointSummary[] = [];
  for (const [endpoint, groups] of groupsByEndpoint) {
    let landscapeUpstream = 0;
    let portraitUpstream = 0;
    let sharedUpstream = 0;
    let endpointDuplicates = 0;
    for (const [gesture, c] of groups) {
      landscapeUpstream += c.landscapeUpstream;
      portraitUpstream += c.portraitUpstream;
      sharedUpstream += c.sharedUpstream;
      endpointDuplicates +=
        duplicateUpstreamCount(c.landscapeUpstream, c.portraitUpstream) +
        sharedTargetDuplicateCount(c.sharedUpstream, !gesture.startsWith(NO_GESTURE));
    }
    out.push({ endpoint, landscapeUpstream, portraitUpstream, sharedUpstream, endpointDuplicates });
  }
  return out.sort((a, b) => b.endpointDuplicates - a.endpointDuplicates || a.endpoint.localeCompare(b.endpoint));
}

export function summarizeEffects(snapshot: EffectTabSnapshot, maxKeys = Number.POSITIVE_INFINITY): EffectTabSummary {
  const byKey = new Map<string, MutableCounts>();
  const firstByKey = new Map<string, EffectEntry>();
  const byTypeAndKey = new Map<EffectTargetType, Map<string, MutableCounts>>();
  for (const entry of snapshot.entries) {
    tally(byKey, entry.canonicalKey, entry);
    if (!firstByKey.has(entry.canonicalKey)) firstByKey.set(entry.canonicalKey, entry);
    let typeGroups = byTypeAndKey.get(entry.targetType);
    if (!typeGroups) {
      typeGroups = new Map();
      byTypeAndKey.set(entry.targetType, typeGroups);
    }
    tally(typeGroups, entry.canonicalKey, entry);
  }

  const keys: EffectKeySummary[] = [];
  for (const [canonicalKey, c] of byKey) {
    const first = firstByKey.get(canonicalKey)!;
    keys.push({ keyId: opaqueEffectKeyId(first), kind: first.kind, method: first.method, url: first.url, ...withDuplicates(c) });
  }
  const upstreamOf = (k: EffectCounts) => k.landscapeUpstream + k.portraitUpstream + k.sharedUpstream;
  keys.sort(
    (a, b) =>
      b.duplicateUpstream - a.duplicateUpstream ||
      upstreamOf(b) - upstreamOf(a) ||
      a.keyId.localeCompare(b.keyId),
  );

  const byTargetType: Partial<Record<EffectTargetType, EffectCounts>> = {};
  for (const [targetType, groups] of byTypeAndKey) {
    byTargetType[targetType] = sumCounts(groups.values());
  }

  const endpoints = summarizeEndpoints(snapshot.entries);
  return {
    tabId: snapshot.tabId,
    keys: keys.slice(0, maxKeys),
    endpoints: endpoints.slice(0, maxKeys),
    totals: {
      ...sumCounts(byKey.values()),
      endpointDuplicates: endpoints.reduce((acc, e) => acc + e.endpointDuplicates, 0),
      entries: snapshot.entries.length,
      distinctKeys: byKey.size,
      dropped: snapshot.dropped,
    },
    byTargetType,
  };
}
