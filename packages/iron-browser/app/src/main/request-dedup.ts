import { FOLLOWER_STORAGE_RESTORE, followerStorageIsolationScript } from './follower-storage-isolation';
import crypto from 'node:crypto';
import zlib from 'node:zlib';
import type { WebContents } from 'electron';
import {
  buildDedupCacheKey,
  canonicalizeDiscriminatingHeaders,
  getContentEncodings,
  hasBinaryOrLossyPostData,
  isCacheableDedupStatus,
  isJsonContentType,
  isRedirectWithLocation,
  NAVIGATION_EFFECT_RESOURCE_TYPES,
  isStreamContentType,
  MAX_BODY_BYTES,
  MUTATION_METHODS,
  MAX_REPLAY_BODY_BYTES,
  normalizeRequestForDedup,
  parseAuthoritativeHttpOrigin,
  parseContentLengthHeader,
  remapJsonCorrelationValues,
  sanitizeReplayHeaders,
  shouldSkipResponseBodyFetch,
  type HeaderMapInput,
  type NormalizedDedupRequest,
} from '../shared/request-dedup-core';
import {
  NETWORK_ENABLE_PARAMS_IDENTICAL_FOR_EVERY_PARTICIPANT_SINCE_LAST_CALL_WINS,
  CHILD_SESSION_VERDICT,
  type ChildSessionInfo,
  type ChildSessionVerdict,
  type CoordinatedDebuggerClient,
  type DebuggerTarget,
} from './debugger-coordinator';
import {
  LeaderFollowerMatcher,
  SYSTEM_SLOT_CLOCK,
  type SlotClock,
  type SlotTimer,
  type UnclaimedFlight,
  type UnmatchedReason,
} from './leader-follower-matcher';
import { structuralIdentityOf, structurallyCompatible, type StructuralIdentity } from '../shared/structural-identity';

export const MUTATION_TTL_MS = 2500;
export const INFLIGHT_WAIT_TIMEOUT_MS = 8000;
export const BODY_FETCH_TIMEOUT_MS = 2500;
export const MAX_TOTAL_SLOTS = 64;
export const MAX_QUEUED_PER_KEY = 4;
export const MAX_TOTAL_BUFFERED_BYTES = 16 * 1024 * 1024;
export const LEADER_FLIGHT_MAX_LIFETIME_MS = 300_000;
export const MAX_FOLLOWER_WAITERS_PER_TAB = MAX_TOTAL_SLOTS;
export const MAX_TRACKED_LEADER_KEYS = 256;
const BLOCKED_BY_CLIENT = 'BlockedByClient';
const CHILD_SESSION_DETACHED = 'Target.detachedFromTarget';
const CDP = {
  fetchRequestPaused: 'Fetch.requestPaused',
  fetchContinueRequest: 'Fetch.continueRequest',
  fetchDisable: 'Fetch.disable',
  fetchEnable: 'Fetch.enable',
  setBypassServiceWorker: 'Network.setBypassServiceWorker',
  addScriptOnNewDocument: 'Page.addScriptToEvaluateOnNewDocument',
  removeScriptOnNewDocument: 'Page.removeScriptToEvaluateOnNewDocument',
  runtimeEvaluate: 'Runtime.evaluate',
  runIfWaitingForDebugger: 'Runtime.runIfWaitingForDebugger',
  networkLoadingFailed: 'Network.loadingFailed',
} as const;
const DOCUMENT_RESOURCE_TYPE = 'Document';
const ORIGIN_HEADER = 'origin';
const CONTENT_TYPE_HEADER = 'content-type';
const FORM_CONTENT_TYPE = /^\s*application\/x-www-form-urlencoded\b/i;
const requestMayAlreadyBeClosed = (): void => undefined;
const tolerateDetachWhileDisabling = (): void => undefined;

interface PausedDedupRequest {
  method: string;
  url: string;
  resourceType: string;
  networkId: string;
  requestHeaders: HeaderMapInput | undefined;
  normalized: NormalizedDedupRequest;
  headerDigest: string;
  postData: string | undefined;
  formEncoded: boolean;
}

function normalizePausedRequest(requestId: string, params: Record<string, unknown>): PausedDedupRequest | null {
  const req = (params.request ?? {}) as Record<string, unknown>;
  const hasPostData = req.hasPostData === true;
  if (hasPostData && hasNonTextPostDataEntries(req.postDataEntries)) return null;
  const method = typeof req.method === 'string' ? req.method : 'GET';
  const url = typeof req.url === 'string' ? req.url : '';
  const resourceType = typeof params.resourceType === 'string' ? params.resourceType : '';
  const requestHeaders = extractRequestHeaders(req.headers);
  const normalized = normalizeRequestForDedup({
    method,
    url,
    resourceType,
    postData: req.postData as string | undefined,
    hasPostData,
    requestHeaders,
  });
  if (!normalized.eligible) return null;
  return {
    method,
    url,
    resourceType,
    networkId: typeof params.networkId === 'string' ? params.networkId : requestId,
    requestHeaders,
    normalized,
    headerDigest: crypto.createHash('sha256').update(canonicalizeDiscriminatingHeaders(requestHeaders)).digest('hex'),
    postData: req.postData as string | undefined,
    formEncoded: FORM_CONTENT_TYPE.test(requestHeaderValue(requestHeaders, CONTENT_TYPE_HEADER)),
  };
}

function entryFor<K, V>(map: Map<K, V>, key: K, create: () => V): V {
  const existing = map.get(key);
  if (existing !== undefined) return existing;
  const created = create();
  map.set(key, created);
  return created;
}

function runIgnoringCleanupFailure(cleanup: () => void): void {
  try {
    cleanup();
  } catch {
    return;
  }
}
const SUBFRAME_ORIGIN_PREFIX = 'subframe:';
const CHILD_PREPARE_DEADLINE_MS = 1500;
const SERVICE_WORKER_TARGET = 'service_worker';
const CHILD_KEY_SCOPE_BY_TARGET_TYPE: ReadonlyMap<string, string> = new Map([
  ['iframe', SUBFRAME_ORIGIN_PREFIX],
  [SERVICE_WORKER_TARGET, ''],
]);
const FOLLOWER_DATABASE_PREFIX = '__iron_follower__:';
export const FOLLOWER_SHARED_STATE_ISOLATION = [
  "(()=>{const R='__ironFollowerRestore';if(globalThis[R])return;const undo=[];",
  "const def=(o,k,v)=>Object.defineProperty(o,k,{value:v,configurable:true,writable:true});",
  "const keep=(o,k)=>{const d=Object.getOwnPropertyDescriptor(o,k);undo.push(()=>{if(d)Object.defineProperty(o,k,d);else delete o[k];});};",
  "if(typeof ServiceWorker!=='undefined'){const s=ServiceWorker.prototype;keep(s,'postMessage');def(s,'postMessage',function postMessage(){});}",
  "if(typeof IDBFactory!=='undefined'){const P=" + JSON.stringify(FOLLOWER_DATABASE_PREFIX) + ";const f=IDBFactory.prototype;",
  "const nativeOpen=f.open,nativeDelete=f.deleteDatabase,nativeList=f.databases;keep(f,'open');keep(f,'deleteDatabase');",
  "def(f,'open',function open(...a){if(a.length===0)return nativeOpen.call(this);a[0]=P+String(a[0]);return nativeOpen.apply(this,a);});",
  "def(f,'deleteDatabase',function deleteDatabase(...a){if(a.length===0)return nativeDelete.call(this);a[0]=P+String(a[0]);return nativeDelete.apply(this,a);});",
  "if(nativeList){keep(f,'databases');def(f,'databases',async function databases(){return (await nativeList.call(this)).filter((d)=>d.name.startsWith(P)).map((d)=>({...d,name:d.name.slice(P.length)}));});}",
  "const db=typeof IDBDatabase!=='undefined'?IDBDatabase.prototype:null;const nd=db&&Object.getOwnPropertyDescriptor(db,'name');",
  "if(nd&&nd.get){keep(db,'name');Object.defineProperty(db,'name',{get(){const n=nd.get.call(this);return n.startsWith(P)?n.slice(P.length):n;},configurable:true});}}",
  "def(globalThis,R,()=>{undo.reverse().forEach((u)=>u());delete globalThis[R];});})();",
  followerStorageIsolationScript(FOLLOWER_DATABASE_PREFIX),
].join('');
export const FOLLOWER_SHARED_STATE_RESTORE =
  "globalThis.__ironFollowerRestore&&globalThis.__ironFollowerRestore();" + FOLLOWER_STORAGE_RESTORE;

interface InterceptedChildSession {
  keyScope: string;
  targetId: string;
  sharedStateIsolation: { script: string | null } | null;
}

function requestHeaderValue(headers: HeaderMapInput | undefined, lowerName: string): string {
  const pairs = Array.isArray(headers)
    ? headers.map((h) => [h.name, h.value] as const)
    : Object.entries((headers ?? {}) as Record<string, string>);
  return pairs.find(([name]) => name.toLowerCase() === lowerName)?.[1] ?? '';
}

function requestOriginHeader(headers: HeaderMapInput | undefined): string {
  return requestHeaderValue(headers, ORIGIN_HEADER);
}
const LEADER_OUTCOME_UNKNOWN = 'Failed';

const fatalUtf8Decoder = new TextDecoder('utf-8', { fatal: true });

const yieldOutOfFetchEvent = (): Promise<void> =>
  new Promise<void>((resolve) => {
    if (typeof setImmediate === 'function') {
      setImmediate(resolve);
    } else {
      setTimeout(resolve, 0);
    }
  });

function hasNonTextPostDataEntries(entries: unknown): boolean {
  if (entries === undefined) return false;
  if (!Array.isArray(entries)) return true;
  if (entries.length === 0) return false;

  const chunks: Buffer[] = [];
  let totalBytes = 0;
  for (const entry of entries) {
    if (!entry || typeof entry !== 'object') {
      return true;
    }
    const rawBytes = (entry as { bytes?: unknown }).bytes;
    if (typeof rawBytes !== 'string') {
      // Non-inline CDP PostDataEntry (e.g. file/blob reference) must fail open.
      return true;
    }
    const buf = Buffer.from(rawBytes, 'base64');
    totalBytes += buf.byteLength;
    if (totalBytes > MAX_BODY_BYTES) {
      return true;
    }
    chunks.push(buf);
  }

  try {
    const decoded = fatalUtf8Decoder.decode(Buffer.concat(chunks));
    return hasBinaryOrLossyPostData(decoded);
  } catch {
    return true;
  }
}

export type DebuggerClient = CoordinatedDebuggerClient;

export const FOLLOWER_POLICY = { failClosed: 'fail-closed', failOpen: 'fail-open' } as const;
export type FollowerDeadlinePolicy = (typeof FOLLOWER_POLICY)[keyof typeof FOLLOWER_POLICY];
export const REPLICATION_ROLE = { leader: 'leader', follower: 'follower' } as const;
export type ReplicationRole = (typeof REPLICATION_ROLE)[keyof typeof REPLICATION_ROLE];

export interface LeaderReplication {
  role: ReplicationRole;
  followerPolicy: FollowerDeadlinePolicy;
  followerDeadlineMs: number;
}

export type DivergenceReason =
  | UnmatchedReason
  | 'leader-outcome-not-mirrorable'
  | 'leader-flight-unclaimed'
  | 'follower-uninstrumented'
  | 'follower-child-uninstrumented'
  | 'replication-disabled'
  | 'replay-failed';

export interface DivergenceReport {
  tabId: string;
  wcId: number;
  reason: DivergenceReason;
  policy: FollowerDeadlinePolicy;
  ordinal: number;
  method: string;
  url: string;
}

export interface DedupViewportContext<T extends DebuggerTarget = WebContents> {
  tabId: string;
  active: boolean;
  pairedWc: T | null;
  getOrigin: (wc: T) => string | null;
  getMainFrameId?: (wc: T) => string | null;
  leaderReplication?: LeaderReplication;
}

export type { SlotClock, SlotTimer };

export interface RequestDedupOptions<T extends DebuggerTarget = WebContents> {
  resolveViewportContext: (wcId: number) => DedupViewportContext<T> | null;
  onDedupIncrement?: (wcId: number, countDelta: number) => void;
  onReplayFulfilled?: (wcId: number, networkRequestId: string, dedupIdentityKey: string) => void;
  onViewportActivation?: (wc: T, enabled: boolean) => void;
  onDivergence?: (report: DivergenceReport) => void;
  onFollowerBlocked?: (wcId: number, networkId: string) => void;
  gestureSeqFor?: (tabId: string) => number | null;
  clock?: SlotClock;
  ttlMs?: number;
  inflightWaitTimeoutMs?: number;
  bodyFetchTimeoutMs?: number;
}

interface BufferedResponse {
  ok: boolean;
  responseCode: number;
  responseHeaders: Array<{ name: string; value: string }>;
  bodyBase64: string;
  isJson: boolean;
  networkErrorReason?: string;
}

interface DedupSlot {
  cacheKey: string;
  tabId: string;
  originWcId: number;
  initiatorOrigin: string;
  volatileValues: Record<string, string>;
  isMutation: boolean;
  mirrorsRedirect: boolean;
  createdAt: number;
  expiresAt: number;
  promise: Promise<BufferedResponse>;
  resolve: (res: BufferedResponse) => void;
  resolved: boolean;
  consumed: boolean;
  removed: boolean;
  bufferedBytes: number;
  cleanupTimer: SlotTimer | null;
  networkKey: string;
  retainMs: number;
  mirrorsErrorStatus: boolean;
}

export interface FetchPort<T> {
  wc: T;
  sessionId?: string;
}

interface LeaderModeRequest {
  requestId: string;
  networkId: string;
  tabId: string;
  cacheKey: string;
  pageOrigin: string;
  method: string;
  url: string;
  resourceType: string;
  normalized: NormalizedDedupRequest;
  structuralScope: string;
  postData: string | undefined;
  formEncoded: boolean;
}

interface SlotLifetime {
  inflightMs: number;
  retainMs: number;
}

interface LeaderFlight {
  slot: DedupSlot;
  method: string;
  url: string;
}

interface FollowerRequest {
  requestId: string;
  networkId: string;
  tabId: string;
  cacheKey: string;
  method: string;
  url: string;
  normalizedKey: string;
  volatileValues: Record<string, string>;
  structural: StructuralIdentity | undefined;
}

const FAIL_RESPONSE: BufferedResponse = {
  ok: false,
  responseCode: 0,
  responseHeaders: [],
  bodyBase64: '',
  isJson: false,
};

const networkFailure = (networkErrorReason: string): BufferedResponse => ({ ...FAIL_RESPONSE, networkErrorReason });
const isMirrorableErrorStatus = (status: number): boolean => status >= 400 && status <= 599;

const FETCH_PATTERNS = ['XHR', 'Fetch', 'Document', 'Ping'].flatMap((resourceType) =>
  ['Request', 'Response'].flatMap((requestStage) =>
    ['http://*', 'https://*'].map((urlPattern) => ({ urlPattern, resourceType, requestStage })),
  ),
);

function extractRequestHeaders(raw: unknown): HeaderMapInput | undefined {
  if (!raw || typeof raw !== 'object') return undefined;
  if (Array.isArray(raw)) {
    const out: Array<{ name: string; value: string }> = [];
    for (const item of raw) {
      if (
        item &&
        typeof item === 'object' &&
        typeof (item as { name?: unknown }).name === 'string' &&
        typeof (item as { value?: unknown }).value === 'string'
      ) {
        out.push({
          name: (item as { name: string }).name,
          value: (item as { value: string }).value,
        });
      }
    }
    return out;
  }
  const record: Record<string, string> = {};
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof v === 'string') {
      record[k] = v;
    }
  }
  return record;
}

interface DecompressOptions {
  isJson: boolean;
  base64Encoded: boolean;
}

function isValidUtf8Json(buf: Buffer): boolean {
  if (buf.length === 0) return false;
  try {
    const text = new TextDecoder('utf-8', { fatal: true }).decode(buf);
    JSON.parse(text);
    return true;
  } catch {
    return false;
  }
}

function isValidUtf8TextWithoutNul(buf: Buffer): boolean {
  if (buf.includes(0)) return false;
  try {
    new TextDecoder('utf-8', { fatal: true }).decode(buf);
    return true;
  } catch {
    return false;
  }
}

function decompressResponseBody(
  rawBuf: Buffer,
  encodings: string[],
  opts: DecompressOptions = { isJson: false, base64Encoded: true },
): Buffer | null {
  if (encodings.length === 0) {
    return rawBuf.length <= MAX_REPLAY_BODY_BYTES ? rawBuf : null;
  }

  const outerEnc = encodings[encodings.length - 1];
  const hasGzipMagic =
    (outerEnc === 'gzip' || outerEnc === 'x-gzip') &&
    rawBuf.length >= 2 &&
    rawBuf[0] === 0x1f &&
    rawBuf[1] === 0x8b;

  let buf = rawBuf;
  let hitSizeLimit = false;
  let failed = false;

  for (let i = encodings.length - 1; i >= 0; i -= 1) {
    const enc = encodings[i]!;
    try {
      if (enc === 'gzip' || enc === 'x-gzip') {
        buf = zlib.gunzipSync(buf, { maxOutputLength: MAX_REPLAY_BODY_BYTES });
      } else if (enc === 'br') {
        buf = zlib.brotliDecompressSync(buf, { maxOutputLength: MAX_REPLAY_BODY_BYTES });
      } else if (enc === 'deflate') {
        try {
          buf = zlib.inflateSync(buf, { maxOutputLength: MAX_REPLAY_BODY_BYTES });
        } catch (err) {
          if ((err as { code?: string })?.code === 'Z_DATA_ERROR') {
            buf = zlib.inflateRawSync(buf, { maxOutputLength: MAX_REPLAY_BODY_BYTES });
          } else {
            if ((err as { code?: string })?.code === 'ERR_BUFFER_TOO_LARGE') {
              hitSizeLimit = true;
            }
            failed = true;
            break;
          }
        }
      } else {
        return null;
      }
    } catch (err) {
      if ((err as { code?: string })?.code === 'ERR_BUFFER_TOO_LARGE') {
        hitSizeLimit = true;
      }
      failed = true;
      break;
    }
    if (buf.length > MAX_REPLAY_BODY_BYTES) {
      hitSizeLimit = true;
      failed = true;
      break;
    }
  }

  if (!failed) {
    return buf;
  }
  if (hitSizeLimit || hasGzipMagic) {
    return null;
  }

  // Chromium 134 / Electron 35 Fetch.getResponseBody may return already-decompressed bytes
  // even when Content-Encoding remains in responseHeaders.
  if (opts.isJson) {
    return isValidUtf8Json(rawBuf) ? rawBuf : null;
  }
  if (!opts.base64Encoded && isValidUtf8TextWithoutNul(rawBuf)) {
    return rawBuf;
  }
  return null;
}

const LEADER_FLIGHT_LIFETIME: SlotLifetime = {
  inflightMs: LEADER_FLIGHT_MAX_LIFETIME_MS,
  retainMs: LEADER_FLIGHT_MAX_LIFETIME_MS,
};

const toleratePageDomainMissingOnMinimalTargets = (): undefined => undefined;
const requestAlreadyClosedByRenderer = (): false => false;
const laterResolveMainFrameFromContextOrFrameNavigated = (): undefined => undefined;
const tolerateTransientNetworkEnableSinceTelemetryAlsoEnablesIt = (): undefined => undefined;

function remapReplayBodyOrKeepPrimaryBytes(
  buffered: BufferedResponse,
  primaryVolatileValues: Record<string, string>,
  followerVolatileValues: Record<string, string>,
): string {
  if (!buffered.isJson || buffered.bodyBase64.length === 0) return buffered.bodyBase64;
  try {
    const decoded = Buffer.from(buffered.bodyBase64, 'base64').toString('utf8');
    const remapped = remapJsonCorrelationValues(decoded, primaryVolatileValues, followerVolatileValues);
    return remapped === decoded ? buffered.bodyBase64 : Buffer.from(remapped, 'utf8').toString('base64');
  } catch {
    return buffered.bodyBase64;
  }
}

export class RequestDedupMiddleware<T extends DebuggerTarget = WebContents> {
  private readonly enabledWcIds = new Set<number>();
  private readonly fetchEnabledWcIds = new Set<number>();
  private readonly desiredEnabledByWcId = new Map<number, boolean>();
  private readonly enableLocks = new Map<number, Promise<void>>();
  private readonly mainFrameIdByWcId = new Map<number, string>();
  private readonly participantUnsubs = new Map<number, () => void>();
  private readonly fetchEnabledChildSessionsByWcId = new Map<number, Map<string, InterceptedChildSession>>();
  private readonly childSessionsByWcId = new Map<number, Map<string, ChildSessionInfo>>();
  private readonly childInterceptionsInFlight = new Map<string, Promise<ChildSessionVerdict>>();
  private readonly heldChildSessionsByWcId = new Map<number, Set<string>>();
  private readonly serviceWorkerInterceptorByTargetId = new Map<string, { wcId: number; sessionId: string }>();
  private readonly followerIsolationScriptByWcId = new Map<number, string>();
  private readonly slotsByKey = new Map<string, DedupSlot[]>();
  private readonly allSlots = new Set<DedupSlot>();
  private readonly inFlightByNetworkKey = new Map<string, DedupSlot>();
  private readonly dedupCountByTab = new Map<string, number>();
  private readonly leaderMatchers = new Map<string, LeaderFollowerMatcher<LeaderFlight, StructuralIdentity>>();
  private totalBufferedBytes = 0;

  private readonly ttlMs: number;
  private readonly inflightWaitTimeoutMs: number;
  private readonly bodyFetchTimeoutMs: number;
  private readonly clock: SlotClock;

  constructor(
    private readonly coordinator: DebuggerClient,
    private readonly options: RequestDedupOptions<T>,
  ) {
    this.ttlMs = options.ttlMs ?? MUTATION_TTL_MS;
    this.inflightWaitTimeoutMs = options.inflightWaitTimeoutMs ?? INFLIGHT_WAIT_TIMEOUT_MS;
    this.bodyFetchTimeoutMs = options.bodyFetchTimeoutMs ?? BODY_FETCH_TIMEOUT_MS;
    this.clock = options.clock ?? SYSTEM_SLOT_CLOCK;
  }

  getTabDedupCount(tabId: string): number {
    return this.dedupCountByTab.get(tabId) ?? 0;
  }

  getTotalBufferedBytes(): number {
    return this.totalBufferedBytes;
  }

  getActiveSlotCount(): number {
    return this.allSlots.size;
  }

  isViewportEnabled(wcId: number): boolean {
    return this.enabledWcIds.has(wcId);
  }

  notePairedNavigation(sourceWc: T, sourceAlreadyCommitted: boolean): void {
    const ctx = sourceWc.isDestroyed() ? null : this.options.resolveViewportContext(sourceWc.id);
    if (!ctx?.leaderReplication) return;
    this.matcherFor(ctx.tabId, ctx.leaderReplication).pairedNavigationStarted(
      sourceAlreadyCommitted ? ctx.leaderReplication.role : null,
    );
  }

  clearTabSlots(tabId: string): void {
    this.restartLeaderTab(tabId);
    const toFail: DedupSlot[] = [];
    for (const slot of this.allSlots) {
      if (slot.tabId === tabId) {
        toFail.push(slot);
      }
    }
    for (const slot of this.inFlightByNetworkKey.values()) {
      if (slot.tabId === tabId) {
        toFail.push(slot);
      }
    }
    for (const slot of toFail) {
      this.finalizeSlot(slot, FAIL_RESPONSE, 0);
      this.removeSlot(slot);
    }
  }

  clearTab(tabId: string): void {
    this.clearTabSlots(tabId);
    this.dedupCountByTab.delete(tabId);
  }

  disposeWebContents(wcId: number): void {
    const unsub = this.participantUnsubs.get(wcId);
    if (unsub) {
      this.participantUnsubs.delete(wcId);
      runIgnoringCleanupFailure(unsub);
    }
    this.desiredEnabledByWcId.delete(wcId);
    this.enabledWcIds.delete(wcId);
    this.fetchEnabledWcIds.delete(wcId);
    this.mainFrameIdByWcId.delete(wcId);
    this.enableLocks.delete(wcId);
    this.forgetAllChildSessions(wcId);
    this.followerIsolationScriptByWcId.delete(wcId);
    this.failOpenWebContentsSlots(wcId);
  }

  dispose(): void {
    for (const unsub of Array.from(this.participantUnsubs.values())) {
      try {
        unsub();
      } catch {
        continue;
      }
    }
    this.participantUnsubs.clear();
    this.desiredEnabledByWcId.clear();
    this.enabledWcIds.clear();
    this.fetchEnabledWcIds.clear();
    this.mainFrameIdByWcId.clear();
    this.enableLocks.clear();
    for (const tabId of Array.from(this.leaderMatchers.keys())) {
      this.restartLeaderTab(tabId);
    }

    const toFail = [
      ...Array.from(this.allSlots),
      ...Array.from(this.inFlightByNetworkKey.values()),
    ];
    for (const slot of toFail) {
      this.finalizeSlot(slot, FAIL_RESPONSE, 0);
      this.removeSlot(slot);
    }
    this.slotsByKey.clear();
    this.allSlots.clear();
    this.inFlightByNetworkKey.clear();
    this.dedupCountByTab.clear();
    this.totalBufferedBytes = 0;
  }

  async setViewportEnabled(wc: T | null | undefined, enabled: boolean): Promise<void> {
    if (!wc || wc.isDestroyed()) return;
    const wcId = wc.id;
    this.desiredEnabledByWcId.set(wcId, enabled);
    this.options.onViewportActivation?.(wc, enabled);

    if (!enabled) {
      this.enabledWcIds.delete(wcId);
      this.failOpenWebContentsSlots(wcId);
      const ctx = this.options.resolveViewportContext(wcId);
      if (ctx) {
        this.clearTabSlots(ctx.tabId);
      }
    }

    const prev = this.enableLocks.get(wcId) ?? Promise.resolve();
    const task = prev
      .catch(() => {})
      .then(async () => {
        if (wc.isDestroyed()) return;
        const want = this.desiredEnabledByWcId.get(wcId) === true;
        if (want) {
          await this.enableViewportInternal(wc);
        } else {
          await this.disableViewportInternal(wc);
        }
      });

    this.enableLocks.set(wcId, task);
    try {
      await task;
    } finally {
      if (this.enableLocks.get(wcId) === task) {
        this.enableLocks.delete(wcId);
      }
    }
  }

  private ensureParticipant(wc: T): void {
    if (this.participantUnsubs.has(wc.id) || wc.isDestroyed()) return;
    const unsub = this.coordinator.registerParticipant(wc, 'request-dedup', {
      prepareChildSessionWithinOwnDeadline: (child) => this.interceptLeaderModeChildSession(wc, child),
      onChildSessionMessage: (method, params, sessionId) => this.handleChildSessionMessage(wc, sessionId, method, params),
      onMessage: (method, params) => {
        if (method === CHILD_SESSION_DETACHED) {
          this.forgetChildSession(wc.id, (params ?? {}) as Record<string, unknown>);
        } else if (method === 'Fetch.requestPaused') {
          void this.handleRequestPaused({ wc }, (params ?? {}) as Record<string, unknown>);
        } else if (method === 'Network.loadingFailed') {
          this.handleLoadingFailed({ wc }, (params ?? {}) as Record<string, unknown>);
        } else if (method === 'Page.frameNavigated') {
          this.handleFrameNavigated(wc.id, (params ?? {}) as Record<string, unknown>);
        }
      },
      onDetach: () => {
        this.forgetAllChildSessions(wc.id);
        this.followerIsolationScriptByWcId.delete(wc.id);
        this.enabledWcIds.delete(wc.id);
        this.fetchEnabledWcIds.delete(wc.id);
        this.mainFrameIdByWcId.delete(wc.id);
        this.failOpenWebContentsSlots(wc.id);
      },
      onReattach: async () => {
        if (
          this.desiredEnabledByWcId.get(wc.id) === true &&
          this.options.resolveViewportContext(wc.id)?.active === true
        ) {
          await this.setViewportEnabled(wc, true);
        }
      },
      onDestroyed: () => {
        this.disposeWebContents(wc.id);
      },
    });
    this.participantUnsubs.set(wc.id, unsub);
  }

  private async interceptLeaderModeChildSession(wc: T, child: ChildSessionInfo): Promise<ChildSessionVerdict> {
    if (!CHILD_KEY_SCOPE_BY_TARGET_TYPE.has(child.targetType)) return CHILD_SESSION_VERDICT.resume;
    this.rememberChildSession(wc.id, child);
    const verdict = await this.interceptChildOnce(wc, child);
    if (verdict === CHILD_SESSION_VERDICT.keepPaused) this.holdChildSession(wc.id, child.sessionId);
    return verdict;
  }

  private interceptChildOnce(wc: T, child: ChildSessionInfo): Promise<ChildSessionVerdict> {
    const key = `${wc.id}:${child.sessionId}`;
    const inFlight = this.childInterceptionsInFlight.get(key);
    if (inFlight) return inFlight;
    const fallback = (): ChildSessionVerdict => {
      const replication = this.wantsLeaderModeInterception(wc)?.leaderReplication;
      return replication ? this.verdictForUninstrumentedChild(wc, replication, child) : CHILD_SESSION_VERDICT.resume;
    };
    let timer: SlotTimer | null = null;
    const deadline = new Promise<ChildSessionVerdict>((resolve) => {
      timer = this.clock.schedule(() => resolve(fallback()), CHILD_PREPARE_DEADLINE_MS);
    });
    const attempt = this.interceptChildIfLeaderMode(wc, child).catch(fallback);
    const settled = Promise.race([attempt, deadline]).finally(() => {
      if (timer) this.clock.cancel(timer);
      this.childInterceptionsInFlight.delete(key);
    });
    this.childInterceptionsInFlight.set(key, settled);
    return settled;
  }

  private holdChildSession(wcId: number, sessionId: string): void {
    entryFor(this.heldChildSessionsByWcId, wcId, () => new Set()).add(sessionId);
  }

  private async releaseHeldChildSessions(wc: T): Promise<void> {
    const held = this.heldChildSessionsByWcId.get(wc.id);
    this.heldChildSessionsByWcId.delete(wc.id);
    if (!held || wc.isDestroyed() || !this.coordinator.isAttached(wc)) return;
    await Promise.allSettled(
      Array.from(held, (sessionId) => this.coordinator.sendCommand(wc, CDP.runIfWaitingForDebugger, {}, sessionId)),
    );
  }

  private rememberChildSession(wcId: number, child: ChildSessionInfo): void {
    entryFor(this.childSessionsByWcId, wcId, () => new Map()).set(child.sessionId, child);
  }

  private async interceptRememberedChildren(wc: T): Promise<void> {
    const intercepted = this.fetchEnabledChildSessionsByWcId.get(wc.id);
    const pending = Array.from(this.childSessionsByWcId.get(wc.id)?.values() ?? []).filter((c) => !intercepted?.has(c.sessionId));
    await Promise.allSettled(pending.map((child) => this.interceptChildOnce(wc, child)));
  }

  private wantsLeaderModeInterception(wc: T): DedupViewportContext<T> | null {
    const ctx = wc.isDestroyed() ? null : this.options.resolveViewportContext(wc.id);
    const wanted = ctx?.active === true && ctx.leaderReplication !== undefined && this.desiredEnabledByWcId.get(wc.id) === true;
    return wanted ? ctx : null;
  }

  private async interceptChildIfLeaderMode(wc: T, child: ChildSessionInfo): Promise<ChildSessionVerdict> {
    const replication = this.wantsLeaderModeInterception(wc)?.leaderReplication;
    const keyScope = CHILD_KEY_SCOPE_BY_TARGET_TYPE.get(child.targetType);
    if (!replication || keyScope === undefined) return CHILD_SESSION_VERDICT.resume;
    const isServiceWorker = child.targetType === SERVICE_WORKER_TARGET;
    if (isServiceWorker && !this.mayInterceptServiceWorker(replication, child)) return CHILD_SESSION_VERDICT.resume;
    const owner = { wcId: wc.id, sessionId: child.sessionId };
    if (isServiceWorker) this.serviceWorkerInterceptorByTargetId.set(child.targetId, owner);
    const enabled = await this.coordinator.sendCommand(wc, CDP.fetchEnable, { patterns: FETCH_PATTERNS }, child.sessionId).then(
      () => true,
      () => false,
    );
    if (!enabled) {
      this.releaseServiceWorkerOwnership(child.targetId, wc.id, child.sessionId);
      return this.verdictForUninstrumentedChild(wc, replication, child);
    }
    if (!this.wantsLeaderModeInterception(wc) || !this.childSessionsByWcId.get(wc.id)?.has(child.sessionId)) {
      this.releaseServiceWorkerOwnership(child.targetId, wc.id, child.sessionId);
      await this.coordinator.sendCommand(wc, CDP.fetchDisable, {}, child.sessionId).catch(tolerateDetachWhileDisabling);
      return CHILD_SESSION_VERDICT.resume;
    }
    const sessions = entryFor(this.fetchEnabledChildSessionsByWcId, wc.id, () => new Map());
    const intercepted: InterceptedChildSession = { keyScope, targetId: child.targetId, sharedStateIsolation: null };
    sessions.set(child.sessionId, intercepted);
    if (replication.role === REPLICATION_ROLE.follower && !isServiceWorker) {
      const isolation: { script: string | null } = { script: null };
      intercepted.sharedStateIsolation = isolation;
      isolation.script = await this.isolateFollowerSharedState(wc, child.sessionId);
      const stillIntercepted = this.fetchEnabledChildSessionsByWcId.get(wc.id)?.get(child.sessionId) === intercepted;
      if (!stillIntercepted) await this.restoreFollowerSharedState(wc, isolation.script, child.sessionId);
    }
    return CHILD_SESSION_VERDICT.resume;
  }

  private verdictForUninstrumentedChild(wc: T, replication: LeaderReplication, child: ChildSessionInfo): ChildSessionVerdict {
    if (replication.role !== REPLICATION_ROLE.follower) return CHILD_SESSION_VERDICT.resume;
    const ctx = this.options.resolveViewportContext(wc.id);
    if (ctx) {
      this.notifyDivergenceIsolated({
        tabId: ctx.tabId,
        wcId: wc.id,
        reason: 'follower-child-uninstrumented',
        policy: replication.followerPolicy,
        ordinal: 0,
        method: '',
        url: child.url,
      });
    }
    return replication.followerPolicy === FOLLOWER_POLICY.failOpen ? CHILD_SESSION_VERDICT.resume : CHILD_SESSION_VERDICT.keepPaused;
  }

  private mayInterceptServiceWorker(replication: LeaderReplication, child: ChildSessionInfo): boolean {
    if (replication.role !== REPLICATION_ROLE.leader || !child.targetId) return false;
    const owner = this.serviceWorkerInterceptorByTargetId.get(child.targetId);
    return owner === undefined || this.fetchEnabledChildSessionsByWcId.get(owner.wcId)?.has(owner.sessionId) !== true;
  }

  private handleChildSessionMessage(wc: T, sessionId: string, method: string, rawParams: unknown): void {
    const params = (rawParams ?? {}) as Record<string, unknown>;
    if (method === CHILD_SESSION_DETACHED) {
      this.forgetChildSession(wc.id, params);
    } else if (method === CDP.fetchRequestPaused) {
      void this.handleRequestPaused({ wc, sessionId }, params);
    } else if (method === CDP.networkLoadingFailed) {
      this.handleLoadingFailed({ wc, sessionId }, params);
    }
  }

  private forgetChildSession(wcId: number, params: Record<string, unknown>): void {
    if (typeof params.sessionId !== 'string') return;
    this.childSessionsByWcId.get(wcId)?.delete(params.sessionId);
    this.heldChildSessionsByWcId.get(wcId)?.delete(params.sessionId);
    const sessions = this.fetchEnabledChildSessionsByWcId.get(wcId);
    const child = sessions?.get(params.sessionId);
    sessions?.delete(params.sessionId);
    if (child) this.releaseServiceWorkerOwnership(child.targetId, wcId, params.sessionId);
  }

  private forgetAllChildSessions(wcId: number): void {
    for (const [sessionId, child] of this.fetchEnabledChildSessionsByWcId.get(wcId) ?? []) {
      this.releaseServiceWorkerOwnership(child.targetId, wcId, sessionId);
    }
    this.fetchEnabledChildSessionsByWcId.delete(wcId);
    this.childSessionsByWcId.delete(wcId);
    this.heldChildSessionsByWcId.delete(wcId);
  }

  private releaseServiceWorkerOwnership(targetId: string, wcId: number, sessionId: string): void {
    const owner = this.serviceWorkerInterceptorByTargetId.get(targetId);
    if (owner?.wcId === wcId && owner.sessionId === sessionId) this.serviceWorkerInterceptorByTargetId.delete(targetId);
  }

  private childKeyScope(port: FetchPort<T>): string | undefined {
    if (port.sessionId === undefined) return SUBFRAME_ORIGIN_PREFIX;
    return this.fetchEnabledChildSessionsByWcId.get(port.wc.id)?.get(port.sessionId)?.keyScope;
  }

  private async enableViewportInternal(wc: T): Promise<void> {
    if (wc.isDestroyed() || this.desiredEnabledByWcId.get(wc.id) !== true) return;
    this.ensureParticipant(wc);

    const attached = await this.coordinator.ensureAttached(wc);
    if (!attached || wc.isDestroyed() || this.desiredEnabledByWcId.get(wc.id) !== true) {
      return;
    }

    if (this.enabledWcIds.has(wc.id) && this.fetchEnabledWcIds.has(wc.id)) {
      return;
    }

    await this.coordinator.sendCommand(wc, 'Page.enable').catch(toleratePageDomainMissingOnMinimalTargets);

    if (wc.isDestroyed() || this.desiredEnabledByWcId.get(wc.id) !== true) {
      return;
    }

    const tree = await this.coordinator
      .sendCommand<{ frameTree?: { frame?: { id?: string } } }>(wc, 'Page.getFrameTree')
      .catch(laterResolveMainFrameFromContextOrFrameNavigated);
    const mainId = tree?.frameTree?.frame?.id;
    if (typeof mainId === 'string' && mainId.length > 0) {
      this.mainFrameIdByWcId.set(wc.id, mainId);
    }

    if (wc.isDestroyed() || this.desiredEnabledByWcId.get(wc.id) !== true) {
      return;
    }

    await this.coordinator
      .sendCommand(wc, 'Network.enable', {
        ...NETWORK_ENABLE_PARAMS_IDENTICAL_FOR_EVERY_PARTICIPANT_SINCE_LAST_CALL_WINS,
      })
      .catch(tolerateTransientNetworkEnableSinceTelemetryAlsoEnablesIt);

    if (wc.isDestroyed() || this.desiredEnabledByWcId.get(wc.id) !== true) {
      return;
    }

    try {
      await this.coordinator.sendCommand(wc, 'Fetch.enable', { patterns: FETCH_PATTERNS });
      this.fetchEnabledWcIds.add(wc.id);
    } catch {
      return;
    }
    await this.isolateFollowerViewport(wc);

    if (
      !wc.isDestroyed() &&
      this.desiredEnabledByWcId.get(wc.id) === true &&
      this.coordinator.isAttached(wc)
    ) {
      this.enabledWcIds.add(wc.id);
      await this.interceptRememberedChildren(wc);
    } else {
      await this.disableViewportInternal(wc);
    }
  }

  private async disableViewportInternal(wc: T): Promise<void> {
    this.enabledWcIds.delete(wc.id);
    this.failOpenWebContentsSlots(wc.id);
    await this.disableChildSessionInterception(wc);
    await this.releaseHeldChildSessions(wc);
    await this.releaseFollowerViewportIsolation(wc);

    if (!this.fetchEnabledWcIds.has(wc.id)) {
      return;
    }
    this.fetchEnabledWcIds.delete(wc.id);

    if (!wc.isDestroyed() && this.coordinator.isAttached(wc)) {
      await this.coordinator.sendCommand(wc, CDP.fetchDisable).catch(tolerateDetachWhileDisabling);
    }
  }

  private async isolateFollowerViewport(wc: T): Promise<void> {
    const ctx = this.options.resolveViewportContext(wc.id);
    if (ctx?.leaderReplication?.role !== REPLICATION_ROLE.follower || this.followerIsolationScriptByWcId.has(wc.id)) return;
    this.followerIsolationScriptByWcId.set(wc.id, '');
    const identifier = await this.isolateFollowerSharedState(wc);
    if (this.followerIsolationScriptByWcId.has(wc.id)) this.followerIsolationScriptByWcId.set(wc.id, identifier ?? '');
  }

  private async isolateFollowerSharedState(wc: T, sessionId?: string): Promise<string | null> {
    await this.coordinator.sendCommand(wc, CDP.setBypassServiceWorker, { bypass: true }, sessionId).catch(tolerateDetachWhileDisabling);
    const added = await this.coordinator
      .sendCommand<{ identifier?: string }>(wc, CDP.addScriptOnNewDocument, { source: FOLLOWER_SHARED_STATE_ISOLATION }, sessionId)
      .catch(() => null);
    await this.coordinator
      .sendCommand(wc, CDP.runtimeEvaluate, { expression: FOLLOWER_SHARED_STATE_ISOLATION }, sessionId)
      .catch(tolerateDetachWhileDisabling);
    return added?.identifier ?? null;
  }

  private async restoreFollowerSharedState(wc: T, identifier: string | null, sessionId?: string): Promise<void> {
    await this.coordinator.sendCommand(wc, CDP.setBypassServiceWorker, { bypass: false }, sessionId).catch(tolerateDetachWhileDisabling);
    await this.coordinator
      .sendCommand(wc, CDP.runtimeEvaluate, { expression: FOLLOWER_SHARED_STATE_RESTORE }, sessionId)
      .catch(tolerateDetachWhileDisabling);
    if (identifier) {
      await this.coordinator
        .sendCommand(wc, CDP.removeScriptOnNewDocument, { identifier }, sessionId)
        .catch(tolerateDetachWhileDisabling);
    }
  }

  private async releaseFollowerViewportIsolation(wc: T): Promise<void> {
    const identifier = this.followerIsolationScriptByWcId.get(wc.id);
    if (identifier === undefined) return;
    this.followerIsolationScriptByWcId.delete(wc.id);
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) return;
    await this.restoreFollowerSharedState(wc, identifier || null);
  }

  private async disableChildSessionInterception(wc: T): Promise<void> {
    const sessions = this.fetchEnabledChildSessionsByWcId.get(wc.id);
    this.fetchEnabledChildSessionsByWcId.delete(wc.id);
    if (!sessions) return;
    for (const [sessionId, child] of sessions) this.releaseServiceWorkerOwnership(child.targetId, wc.id, sessionId);
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) return;
    await Promise.allSettled(
      Array.from(sessions, async ([sessionId, child]) => {
        await this.coordinator.sendCommand(wc, CDP.fetchDisable, {}, sessionId).catch(tolerateDetachWhileDisabling);
        if (child.sharedStateIsolation) await this.restoreFollowerSharedState(wc, child.sharedStateIsolation.script, sessionId);
      }),
    );
  }

  private failOpenWebContentsSlots(wcId: number): void {
    const prefix = `${wcId}:`;
    const toFail: DedupSlot[] = [];
    for (const slot of this.allSlots) {
      if (slot.originWcId === wcId || slot.networkKey.startsWith(prefix)) {
        toFail.push(slot);
      }
    }
    for (const [netKey, slot] of this.inFlightByNetworkKey) {
      if (netKey.startsWith(prefix) || slot.originWcId === wcId) {
        toFail.push(slot);
      }
    }
    for (const slot of toFail) {
      this.finalizeSlot(slot, FAIL_RESPONSE, 0);
      this.removeSlot(slot);
    }
  }

  private handleFrameNavigated(wcId: number, params: Record<string, unknown>): void {
    const frame = params.frame as { id?: unknown; parentId?: unknown; url?: unknown } | undefined;
    if (!frame || typeof frame !== 'object') return;
    if (typeof frame.id === 'string' && frame.id.length > 0 && !frame.parentId) {
      this.mainFrameIdByWcId.set(wcId, frame.id);
      this.notePaneDocumentCommitted(wcId, typeof frame.url === 'string' ? frame.url : '');
    }
  }

  private matcherFor(tabId: string, replication: LeaderReplication): LeaderFollowerMatcher<LeaderFlight, StructuralIdentity> {
    let matcher = this.leaderMatchers.get(tabId);
    if (!matcher) {
      matcher = new LeaderFollowerMatcher<LeaderFlight, StructuralIdentity>({
        clock: this.clock,
        structurallyMatches: (leader, follower) => structurallyCompatible(leader, follower, this.clock.now()),
        unclaimedFlightTtlMs: replication.followerDeadlineMs,
        maxPendingPerSide: MAX_FOLLOWER_WAITERS_PER_TAB,
        maxTrackedKeys: MAX_TRACKED_LEADER_KEYS,
        onUnclaimedFlight: (unclaimed) => this.dropUnclaimedLeaderFlight(tabId, replication, unclaimed),
      });
      this.leaderMatchers.set(tabId, matcher);
    }
    return matcher;
  }

  private dropUnclaimedLeaderFlight(
    tabId: string,
    replication: LeaderReplication,
    unclaimed: UnclaimedFlight<LeaderFlight>,
  ): void {
    const { slot, method, url } = unclaimed.flight;
    this.removeSlot(slot);
    this.notifyDivergenceIsolated({
      tabId,
      wcId: slot.originWcId,
      reason: 'leader-flight-unclaimed',
      policy: replication.followerPolicy,
      ordinal: unclaimed.ordinal,
      method,
      url,
    });
  }

  private restartLeaderTab(tabId: string): void {
    const matcher = this.leaderMatchers.get(tabId);
    if (!matcher) return;
    this.leaderMatchers.delete(tabId);
    matcher.restart();
  }

  private notePaneDocumentCommitted(wcId: number, url: string): void {
    const ctx = this.options.resolveViewportContext(wcId);
    if (!ctx?.leaderReplication) return;
    this.matcherFor(ctx.tabId, ctx.leaderReplication).paneNavigated(ctx.leaderReplication.role, url);
  }

  private handleLoadingFailed(port: FetchPort<T>, params: Record<string, unknown>): void {
    const requestId = typeof params.requestId === 'string' ? params.requestId : '';
    if (!requestId) return;
    const netKey = this.networkKeyOf(port, requestId);
    const slot = this.inFlightByNetworkKey.get(netKey);
    if (!slot) return;
    this.finalizeSlot(slot, FAIL_RESPONSE, 0);
    this.removeSlot(slot);
  }

  private removeSlot(slot: DedupSlot): void {
    if (slot.removed) return;
    slot.removed = true;
    if (slot.cleanupTimer) {
      this.clock.cancel(slot.cleanupTimer);
      slot.cleanupTimer = null;
    }
    this.allSlots.delete(slot);
    if (slot.bufferedBytes > 0) {
      this.totalBufferedBytes = Math.max(0, this.totalBufferedBytes - slot.bufferedBytes);
      slot.bufferedBytes = 0;
    }
    const queue = this.slotsByKey.get(slot.cacheKey);
    if (queue) {
      const idx = queue.indexOf(slot);
      if (idx !== -1) {
        queue.splice(idx, 1);
      }
      if (queue.length === 0) {
        this.slotsByKey.delete(slot.cacheKey);
      }
    }
    if (this.inFlightByNetworkKey.get(slot.networkKey) === slot) {
      this.inFlightByNetworkKey.delete(slot.networkKey);
    }
  }

  private evictOldestSlot(excludeSlot?: DedupSlot): boolean {
    let candidate: DedupSlot | null = null;
    for (const slot of this.allSlots) {
      if (slot === excludeSlot || slot.removed) continue;
      if (slot.resolved) {
        candidate = slot;
        break;
      }
      if (!candidate) {
        candidate = slot;
      }
    }
    if (!candidate) return false;
    if (!candidate.resolved) {
      this.finalizeSlot(candidate, FAIL_RESPONSE, 0);
    }
    this.removeSlot(candidate);
    return true;
  }

  private pruneExpiredInQueue(cacheKey: string, now: number): DedupSlot[] | undefined {
    const queue = this.slotsByKey.get(cacheKey);
    if (!queue) return undefined;
    for (let i = queue.length - 1; i >= 0; i -= 1) {
      const s = queue[i]!;
      if (s.removed || s.consumed || (s.resolved && now > s.expiresAt)) {
        this.removeSlot(s);
      }
    }
    return this.slotsByKey.get(cacheKey);
  }

  private finalizeSlot(
    slot: DedupSlot,
    response: BufferedResponse,
    bufferedBytes: number,
  ): void {
    if (slot.resolved) return;
    slot.resolved = true;
    if (slot.cleanupTimer) {
      this.clock.cancel(slot.cleanupTimer);
      slot.cleanupTimer = null;
    }
    if (this.inFlightByNetworkKey.get(slot.networkKey) === slot) {
      this.inFlightByNetworkKey.delete(slot.networkKey);
    }

    if (!response.ok || slot.consumed || slot.removed || bufferedBytes > MAX_TOTAL_BUFFERED_BYTES) {
      slot.expiresAt = 0;
      slot.resolve(response);
      this.removeSlot(slot);
      return;
    }

    while (this.totalBufferedBytes + bufferedBytes > MAX_TOTAL_BUFFERED_BYTES) {
      if (!this.evictOldestSlot(slot)) {
        slot.expiresAt = 0;
        slot.resolve(FAIL_RESPONSE);
        this.removeSlot(slot);
        return;
      }
    }

    slot.bufferedBytes = bufferedBytes;
    this.totalBufferedBytes += bufferedBytes;
    slot.expiresAt = this.clock.now() + slot.retainMs;
    slot.resolve(response);

    if (slot.retainMs <= 0) {
      this.removeSlot(slot);
    } else {
      slot.cleanupTimer = this.clock.schedule(() => {
        this.removeSlot(slot);
      }, slot.retainMs);
    }
  }

  private async sendFetchCommand<R = unknown>(
    port: FetchPort<T>,
    method: string,
    params: Record<string, unknown>,
  ): Promise<R> {
    const { wc } = port;
    // Chromium 134 (Electron 35) InterceptionJob UAF guard:
    // InterceptionJob::NotifyClient emits Fetch.requestPaused synchronously inside
    // RequestBodyCollector::Collect() before assigning `this->body_collector_`.
    // Continuing/fulfilling/failing/reading inside the same V8 MicrotasksScope destroys
    // InterceptionJob before Collect() returns (PartitionAlloc 0xefef... SIGSEGV).
    await yieldOutOfFetchEvent();
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) {
      throw new Error(`Debugger detached before ${method}`);
    }
    return this.coordinator.sendCommand<R>(wc, method, params, port.sessionId);
  }

  private async safeContinueRequest(port: FetchPort<T>, requestId: string): Promise<void> {
    const { wc } = port;
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) return;
    await this.sendFetchCommand(port, CDP.fetchContinueRequest, { requestId }).catch(requestMayAlreadyBeClosed);
  }

  private async safeContinueResponse(
    port: FetchPort<T>,
    requestId: string,
    responseErrorReason?: string,
  ): Promise<void> {
    const { wc } = port;
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) return;
    try {
      await this.sendFetchCommand(port, 'Fetch.continueResponse', { requestId });
    } catch {
      if (responseErrorReason && !wc.isDestroyed() && this.coordinator.isAttached(wc)) {
        try {
          await this.sendFetchCommand(port, 'Fetch.failRequest', {
            requestId,
            errorReason: responseErrorReason,
          });
        } catch {
          // Request may already be cancelled/closed.
        }
      }
    }
  }

  private resolveMainFrameId(wc: T, ctx: DedupViewportContext<T>): string | null {
    const provided = ctx.getMainFrameId?.(wc);
    if (typeof provided === 'string' && provided.length > 0) {
      return provided;
    }
    return this.mainFrameIdByWcId.get(wc.id) ?? null;
  }

  private async handleRequestPaused(port: FetchPort<T>, params: Record<string, unknown>): Promise<void> {
    const { wc } = port;
    const requestId = typeof params.requestId === 'string' ? params.requestId : '';
    if (!requestId) return;

    const isResponseStage =
      params.responseStatusCode !== undefined || params.responseErrorReason !== undefined;

    if (isResponseStage) {
      await this.handleResponseStage(port, requestId, params);
      return;
    }

    await this.handleRequestStage(port, requestId, params);
  }

  private async handleRequestStage(
    port: FetchPort<T>,
    requestId: string,
    params: Record<string, unknown>,
  ): Promise<void> {
    const { wc } = port;
    const ctx = wc.isDestroyed() ? null : this.options.resolveViewportContext(wc.id);
    if (port.sessionId !== undefined) {
      await this.handleSubframeRequestStage(port, requestId, params, ctx);
      return;
    }
    if (this.isNavigationEffectOutsideLeaderMode(params, ctx)) {
      await this.safeContinueRequest(port, requestId);
      return;
    }
    if (
      !this.enabledWcIds.has(wc.id) ||
      wc.isDestroyed() ||
      !this.coordinator.isAttached(wc) ||
      !ctx ||
      !ctx.active ||
      !ctx.pairedWc ||
      ctx.pairedWc.isDestroyed()
    ) {
      await this.passThroughOutsideMatcher(port, requestId, params, ctx);
      return;
    }

    const mainFrameId = this.resolveMainFrameId(wc, ctx);
    const isLeaderModeSubframe =
      ctx.leaderReplication !== undefined && mainFrameId !== null && typeof params.frameId === 'string' && params.frameId !== mainFrameId;
    if (isLeaderModeSubframe) {
      await this.handleSubframeRequestStage(port, requestId, params, ctx);
      return;
    }
    if (
      mainFrameId === null ||
      typeof params.frameId !== 'string' ||
      params.frameId !== mainFrameId
    ) {
      await this.passThroughOutsideMatcher(port, requestId, params, ctx);
      return;
    }

    const originA = parseAuthoritativeHttpOrigin(ctx.getOrigin(wc));
    const originB = parseAuthoritativeHttpOrigin(ctx.getOrigin(ctx.pairedWc));
    if (originA === null || originA !== originB) {
      await this.passThroughOutsideMatcher(port, requestId, params, ctx);
      return;
    }

    const paused = normalizePausedRequest(requestId, params);
    if (!paused) {
      await this.passThroughOutsideMatcher(port, requestId, params, ctx);
      return;
    }
    const { method, url, resourceType, networkId, normalized, headerDigest, postData, formEncoded } = paused;

    const cacheKey = buildDedupCacheKey({
      tabId: ctx.tabId,
      initiatorOrigin: originA,
      headerDigest,
      normalizedKey: normalized.key,
    });

    if (ctx.leaderReplication) {
      await this.routeLeaderModeRequest(port, ctx.leaderReplication, {
        requestId,
        networkId,
        tabId: ctx.tabId,
        cacheKey,
        pageOrigin: originA,
        method,
        url,
        resourceType,
        normalized,
        structuralScope: [ctx.tabId, resourceType, originA, headerDigest].join('::'),
        postData,
        formEncoded,
      });
      return;
    }

    const now = this.clock.now();
    const queue = this.pruneExpiredInQueue(cacheKey, now);
    const pairedWcId = ctx.pairedWc.id;

    let matched: DedupSlot | undefined;
    if (queue) {
      for (const s of queue) {
        if (
          !s.consumed &&
          !s.removed &&
          s.originWcId !== wc.id &&
          s.originWcId === pairedWcId &&
          (!s.resolved || now <= s.expiresAt)
        ) {
          matched = s;
          break;
        }
      }
    }

    if (matched) {
      const wasAlreadyResolved = this.claimSlotOnceBeforeAnyAwait(matched, queue, cacheKey);

      let waitTimer: ReturnType<typeof setTimeout> | null = null;
      const buffered = wasAlreadyResolved
        ? await matched.promise
        : await Promise.race<BufferedResponse | null>([
            matched.promise,
            new Promise<null>((resolve) => {
              waitTimer = setTimeout(() => resolve(null), this.inflightWaitTimeoutMs);
            }),
          ]).finally(() => {
            if (waitTimer) clearTimeout(waitTimer);
          });

      const replayed = await this.fulfillFromBufferedFlight(port, matched, buffered, {
        requestId,
        networkId,
        tabId: ctx.tabId,
        normalizedKey: normalized.key,
        volatileValues: normalized.volatileValues,
      });
      if (!replayed) {
        await this.safeContinueRequest(port, requestId);
      }
      return;
    }

    const perKeyQueueFullSoFailOpen = queue !== undefined && queue.length >= MAX_QUEUED_PER_KEY;
    if (perKeyQueueFullSoFailOpen) {
      await this.safeContinueRequest(port, requestId);
      return;
    }

    const slot = this.openInFlightSlot(wc.id, ctx.tabId, cacheKey, originA, normalized.volatileValues, normalized.isMutation, this.networkKeyOf(port, networkId), {
      inflightMs: this.inflightWaitTimeoutMs,
      retainMs: this.ttlMs,
    });

    let targetQueue = this.slotsByKey.get(cacheKey);
    if (!targetQueue) {
      targetQueue = [];
      this.slotsByKey.set(cacheKey, targetQueue);
    }
    targetQueue.push(slot);

    await this.safeContinueRequest(port, requestId);
  }

  private async handleSubframeRequestStage(
    port: FetchPort<T>,
    requestId: string,
    params: Record<string, unknown>,
    ctx: DedupViewportContext<T> | null,
  ): Promise<void> {
    const { wc } = port;
    const replication = ctx?.active ? ctx.leaderReplication : undefined;
    const paused = normalizePausedRequest(requestId, params);
    const initiatorOrigin = paused ? parseAuthoritativeHttpOrigin(requestOriginHeader(paused.requestHeaders)) : null;
    const pageOrigin = ctx ? parseAuthoritativeHttpOrigin(ctx.getOrigin(wc)) : null;
    const keyScope = this.childKeyScope(port);
    if (
      !ctx ||
      !replication ||
      !this.enabledWcIds.has(wc.id) ||
      keyScope === undefined ||
      !ctx.pairedWc ||
      ctx.pairedWc.isDestroyed() ||
      paused === null ||
      initiatorOrigin === null ||
      pageOrigin === null ||
      pageOrigin !== parseAuthoritativeHttpOrigin(ctx.getOrigin(ctx.pairedWc))
    ) {
      await this.passThroughOutsideMatcher(port, requestId, params, ctx);
      return;
    }
    await this.routeLeaderModeRequest(port, replication, {
      requestId,
      networkId: paused.networkId,
      tabId: ctx.tabId,
      cacheKey: buildDedupCacheKey({
        tabId: ctx.tabId,
        initiatorOrigin: keyScope + initiatorOrigin,
        headerDigest: paused.headerDigest,
        normalizedKey: paused.normalized.key,
      }),
      pageOrigin,
      method: paused.method,
      url: paused.url,
      resourceType: paused.resourceType,
      normalized: paused.normalized,
      structuralScope: [ctx.tabId, paused.resourceType, keyScope + initiatorOrigin, paused.headerDigest].join('::'),
      postData: paused.postData,
      formEncoded: paused.formEncoded,
    });
  }

  private async routeLeaderModeRequest(
    port: FetchPort<T>,
    replication: LeaderReplication,
    request: LeaderModeRequest,
  ): Promise<void> {
    const { normalized } = request;
    const structural = this.structuralIdentityOf(request);
    if (replication.role === REPLICATION_ROLE.follower) {
      await this.replayLeaderFlightToFollower(port, replication, {
        requestId: request.requestId,
        networkId: request.networkId,
        tabId: request.tabId,
        cacheKey: request.cacheKey,
        method: request.method,
        url: request.url,
        normalizedKey: normalized.key,
        volatileValues: normalized.volatileValues,
        structural,
      });
      return;
    }
    const slot = this.openInFlightSlot(
      port.wc.id,
      request.tabId,
      request.cacheKey,
      request.pageOrigin,
      normalized.volatileValues,
      normalized.isMutation,
      this.networkKeyOf(port, request.networkId),
      LEADER_FLIGHT_LIFETIME,
    );
    slot.mirrorsErrorStatus = true;
    slot.mirrorsRedirect = request.resourceType === DOCUMENT_RESOURCE_TYPE;
    this.matcherFor(request.tabId, replication).recordLeader(request.cacheKey, { slot, method: request.method, url: request.url }, structural);
    await this.safeContinueRequest(port, request.requestId);
  }

  private structuralIdentityOf(request: LeaderModeRequest): StructuralIdentity | undefined {
    return (
      structuralIdentityOf({
        scope: request.structuralScope,
        method: request.method,
        url: request.url,
        postData: request.postData,
        formEncoded: request.formEncoded,
        gestureSeq: this.options.gestureSeqFor?.(request.tabId) ?? null,
      }) ?? undefined
    );
  }

  private networkKeyOf(port: FetchPort<T>, networkId: string): string {
    return port.sessionId === undefined ? `${port.wc.id}:${networkId}` : `${port.wc.id}:${port.sessionId}:${networkId}`;
  }

  private isNavigationEffectOutsideLeaderMode(
    params: Record<string, unknown>,
    ctx: DedupViewportContext<T> | null,
  ): boolean {
    if (typeof params.resourceType !== 'string' || !NAVIGATION_EFFECT_RESOURCE_TYPES.has(params.resourceType)) return false;
    const method = String((params.request as { method?: unknown } | undefined)?.method ?? 'GET').toUpperCase();
    return !ctx?.active || ctx.leaderReplication === undefined || !MUTATION_METHODS.has(method);
  }

  private openInFlightSlot(
    originWcId: number,
    tabId: string,
    cacheKey: string,
    initiatorOrigin: string,
    volatileValues: Record<string, string>,
    isMutation: boolean,
    networkKey: string,
    lifetime: SlotLifetime,
  ): DedupSlot {
    while (this.allSlots.size >= MAX_TOTAL_SLOTS) {
      if (!this.evictOldestSlot()) {
        break;
      }
    }

    let resolveFn!: (res: BufferedResponse) => void;
    const promise = new Promise<BufferedResponse>((resolve) => {
      resolveFn = resolve;
    });

    const now = this.clock.now();
    const slot: DedupSlot = {
      cacheKey,
      tabId,
      originWcId,
      initiatorOrigin,
      volatileValues,
      isMutation,
      createdAt: now,
      expiresAt: now + lifetime.inflightMs,
      promise,
      resolve: resolveFn,
      resolved: false,
      consumed: false,
      removed: false,
      bufferedBytes: 0,
      cleanupTimer: null,
      networkKey,
      retainMs: lifetime.retainMs,
      mirrorsErrorStatus: false,
      mirrorsRedirect: false,
    };

    slot.cleanupTimer = this.clock.schedule(() => {
      this.finalizeSlot(slot, FAIL_RESPONSE, 0);
      this.removeSlot(slot);
    }, lifetime.inflightMs);

    this.allSlots.add(slot);
    this.inFlightByNetworkKey.set(networkKey, slot);
    return slot;
  }

  private async replayLeaderFlightToFollower(
    port: FetchPort<T>,
    replication: LeaderReplication,
    request: FollowerRequest,
  ): Promise<void> {
    const { wc } = port;
    const claim = await this.matcherFor(request.tabId, replication).claimForFollower(
      request.cacheKey,
      replication.followerDeadlineMs,
      request.structural,
    );
    if (!claim.matched) {
      await this.settleUnmatchedFollower(port, request, replication, claim.ordinal, claim.reason);
      return;
    }
    const { slot } = claim.flight;
    slot.consumed = true;
    if (slot.resolved) {
      this.removeSlot(slot);
    }
    const outcome = await slot.promise;
    await this.mirrorLeaderOutcome(port, replication, request, claim.ordinal, slot, outcome);
  }

  private async mirrorLeaderOutcome(
    port: FetchPort<T>,
    replication: LeaderReplication,
    request: FollowerRequest,
    ordinal: number,
    slot: DedupSlot,
    outcome: BufferedResponse,
  ): Promise<void> {
    const { wc } = port;
    if (outcome.ok && (await this.fulfillFromBufferedFlight(port, slot, outcome, request))) {
      return;
    }
    if (!outcome.ok && outcome.networkErrorReason !== undefined) {
      await this.failFollowerRequest(port, request.requestId, request.networkId, outcome.networkErrorReason);
      return;
    }
    this.reportFollowerDivergence(wc, request, replication, ordinal, outcome.ok ? 'replay-failed' : 'leader-outcome-not-mirrorable');
    await this.failFollowerRequest(port, request.requestId, request.networkId, LEADER_OUTCOME_UNKNOWN);
  }

  private async fulfillFromBufferedFlight(
    port: FetchPort<T>,
    flight: DedupSlot,
    buffered: BufferedResponse | null,
    request: Pick<FollowerRequest, 'requestId' | 'networkId' | 'tabId' | 'normalizedKey' | 'volatileValues'>,
  ): Promise<boolean> {
    const { wc } = port;
    if (!buffered || !buffered.ok || !this.isReplayStillValidAfterWait(wc, request.tabId, flight)) {
      return false;
    }
    const bodyBase64 = remapReplayBodyOrKeepPrimaryBytes(buffered, flight.volatileValues, request.volatileValues);
    const fulfillParams: Record<string, unknown> = {
      requestId: request.requestId,
      responseCode: buffered.responseCode,
      responseHeaders: sanitizeReplayHeaders(buffered.responseHeaders),
    };
    if (bodyBase64.length > 0) {
      fulfillParams.body = bodyBase64;
    }
    const fulfilled = await this.sendFetchCommand(port, 'Fetch.fulfillRequest', fulfillParams).then(
      () => true,
      () => false,
    );
    if (!fulfilled) return false;
    this.dedupCountByTab.set(request.tabId, (this.dedupCountByTab.get(request.tabId) ?? 0) + 1);
    this.notifyReplayObserversIsolated(wc.id, request.networkId, request.normalizedKey);
    return true;
  }

  private async settleUnmatchedFollower(
    port: FetchPort<T>,
    request: FollowerRequest,
    requestedAs: LeaderReplication,
    ordinal: number,
    reason: UnmatchedReason,
  ): Promise<void> {
    const { wc } = port;
    const ctx = this.options.resolveViewportContext(wc.id);
    const replication =
      ctx && ctx.active && ctx.tabId === request.tabId && this.enabledWcIds.has(wc.id)
        ? ctx.leaderReplication
        : undefined;
    if (replication?.role !== REPLICATION_ROLE.follower) {
      this.reportFollowerDivergence(wc, request, requestedAs, ordinal, 'replication-disabled');
      await this.safeContinueRequest(port, request.requestId);
      return;
    }
    this.reportFollowerDivergence(wc, request, replication, ordinal, reason);
    if (replication.followerPolicy === FOLLOWER_POLICY.failOpen) {
      await this.safeContinueRequest(port, request.requestId);
      return;
    }
    await this.failFollowerRequest(port, request.requestId, request.networkId, BLOCKED_BY_CLIENT);
  }

  private async passThroughOutsideMatcher(
    port: FetchPort<T>,
    requestId: string,
    params: Record<string, unknown>,
    ctx: DedupViewportContext<T> | null,
  ): Promise<void> {
    const { wc } = port;
    const replication = ctx?.active ? ctx.leaderReplication : undefined;
    const req = (params.request ?? {}) as Record<string, unknown>;
    const method = typeof req.method === 'string' ? req.method.toUpperCase() : 'GET';
    if (!ctx || replication?.role !== REPLICATION_ROLE.follower || !MUTATION_METHODS.has(method)) {
      await this.safeContinueRequest(port, requestId);
      return;
    }
    this.notifyDivergenceIsolated({
      tabId: ctx.tabId,
      wcId: wc.id,
      reason: 'follower-uninstrumented',
      policy: replication.followerPolicy,
      ordinal: 0,
      method,
      url: typeof req.url === 'string' ? req.url : '',
    });
    if (replication.followerPolicy === FOLLOWER_POLICY.failOpen) {
      await this.safeContinueRequest(port, requestId);
      return;
    }
    const networkId = typeof params.networkId === 'string' ? params.networkId : requestId;
    await this.failFollowerRequest(port, requestId, networkId, BLOCKED_BY_CLIENT);
  }

  private reportFollowerDivergence(
    wc: T,
    request: FollowerRequest,
    replication: LeaderReplication,
    ordinal: number,
    reason: DivergenceReason,
  ): void {
    this.notifyDivergenceIsolated({
      tabId: request.tabId,
      wcId: wc.id,
      reason,
      policy: replication.followerPolicy,
      ordinal,
      method: request.method,
      url: request.url,
    });
  }

  private async failFollowerRequest(port: FetchPort<T>, requestId: string, networkId: string, errorReason: string): Promise<void> {
    const { wc } = port;
    if (await this.safeFailRequest(port, requestId, errorReason)) {
      this.notifyFollowerBlockedIsolated(wc.id, networkId);
    }
  }

  private notifyFollowerBlockedIsolated(wcId: number, networkId: string): void {
    try {
      this.options.onFollowerBlocked?.(wcId, networkId);
    } catch {
      return;
    }
  }

  private notifyDivergenceIsolated(report: DivergenceReport): void {
    try {
      this.options.onDivergence?.(report);
    } catch {
      return;
    }
  }

  private async safeFailRequest(port: FetchPort<T>, requestId: string, errorReason: string): Promise<boolean> {
    const { wc } = port;
    if (wc.isDestroyed() || !this.coordinator.isAttached(wc)) return false;
    return this.sendFetchCommand(port, 'Fetch.failRequest', { requestId, errorReason }).then(
      () => true,
      requestAlreadyClosedByRenderer,
    );
  }

  private notifyReplayObserversIsolated(wcId: number, networkId: string, dedupIdentityKey: string): void {
    const observers = [
      () => this.options.onDedupIncrement?.(wcId, 1),
      () => this.options.onReplayFulfilled?.(wcId, networkId, dedupIdentityKey),
    ];
    for (const notify of observers) {
      try {
        notify();
      } catch {
        continue;
      }
    }
  }

  private claimSlotOnceBeforeAnyAwait(
    matched: DedupSlot,
    queue: DedupSlot[] | undefined,
    cacheKey: string,
  ): boolean {
    matched.consumed = true;
    if (queue) {
      const idx = queue.indexOf(matched);
      if (idx !== -1) {
        queue.splice(idx, 1);
      }
      if (queue.length === 0) {
        this.slotsByKey.delete(cacheKey);
      }
    }
    const wasAlreadyResolved = matched.resolved;
    if (wasAlreadyResolved) {
      this.removeSlot(matched);
    }
    return wasAlreadyResolved;
  }

  private isReplayStillValidAfterWait(wc: T, tabId: string, matched: DedupSlot): boolean {
    const postCtx = this.options.resolveViewportContext(wc.id);
    const postOriginA = postCtx ? parseAuthoritativeHttpOrigin(postCtx.getOrigin(wc)) : null;
    const postOriginB =
      postCtx && postCtx.pairedWc && !postCtx.pairedWc.isDestroyed()
        ? parseAuthoritativeHttpOrigin(postCtx.getOrigin(postCtx.pairedWc))
        : null;
    return (
      !wc.isDestroyed() &&
      this.coordinator.isAttached(wc) &&
      this.enabledWcIds.has(wc.id) &&
      postCtx !== null &&
      postCtx.active === true &&
      postCtx.tabId === tabId &&
      postOriginA !== null &&
      postOriginA === matched.initiatorOrigin &&
      postOriginA === postOriginB
    );
  }

  private async handleResponseStage(
    port: FetchPort<T>,
    requestId: string,
    params: Record<string, unknown>,
  ): Promise<void> {
    const { wc } = port;
    const networkId = typeof params.networkId === 'string' ? params.networkId : requestId;
    const netKey = this.networkKeyOf(port, networkId);
    const slot = this.inFlightByNetworkKey.get(netKey);
    const responseErrorReason =
      typeof params.responseErrorReason === 'string' ? params.responseErrorReason : undefined;

    if (!slot) {
      await this.safeContinueResponse(port, requestId, responseErrorReason);
      return;
    }
    this.inFlightByNetworkKey.delete(netKey);

    try {
      if (responseErrorReason || !this.enabledWcIds.has(wc.id) || slot.removed) {
        this.finalizeSlot(slot, responseErrorReason ? networkFailure(responseErrorReason) : FAIL_RESPONSE, 0);
        return;
      }

      const responseCode =
        typeof params.responseStatusCode === 'number' ? params.responseStatusCode : 200;
      const rawHeaders = Array.isArray(params.responseHeaders)
        ? (params.responseHeaders as Array<{ name?: string; value?: string }>)
        : [];
      const responseHeaders = rawHeaders
        .filter((h) => typeof h.name === 'string' && typeof h.value === 'string')
        .map((h) => ({ name: h.name!, value: h.value! }));

      const mirrorable =
        isCacheableDedupStatus(responseCode) ||
        (slot.mirrorsErrorStatus && isMirrorableErrorStatus(responseCode)) ||
        (slot.mirrorsRedirect && isRedirectWithLocation(responseCode, responseHeaders));
      if (!mirrorable) {
        this.finalizeSlot(slot, FAIL_RESPONSE, 0);
        return;
      }

      if (isStreamContentType(responseHeaders)) {
        this.finalizeSlot(slot, FAIL_RESPONSE, 0);
        return;
      }

      const contentLength = parseContentLengthHeader(responseHeaders);
      if (contentLength !== null && contentLength > MAX_REPLAY_BODY_BYTES) {
        this.finalizeSlot(slot, FAIL_RESPONSE, 0);
        return;
      }

      const encodings = getContentEncodings(responseHeaders);
      for (const enc of encodings) {
        if (enc !== 'gzip' && enc !== 'x-gzip' && enc !== 'br' && enc !== 'deflate') {
          this.finalizeSlot(slot, FAIL_RESPONSE, 0);
          return;
        }
      }

      let bodyBase64 = '';
      let bufferedBytes = 0;

      if (!shouldSkipResponseBodyFetch(responseCode)) {
        let bodyTimer: ReturnType<typeof setTimeout> | null = null;
        const bodyRes = (await Promise.race([
          this.sendFetchCommand<{ body?: string; base64Encoded?: boolean }>(port,
            'Fetch.getResponseBody',
            { requestId },
          ),
          new Promise<null>((resolve) => {
            bodyTimer = setTimeout(() => resolve(null), this.bodyFetchTimeoutMs);
          }),
        ]).finally(() => {
          if (bodyTimer) clearTimeout(bodyTimer);
        })) as { body?: string; base64Encoded?: boolean } | null;

        if (!bodyRes) {
          this.finalizeSlot(slot, FAIL_RESPONSE, 0);
          return;
        }

        const rawBody = bodyRes.body ?? '';
        const rawBuf = bodyRes.base64Encoded
          ? Buffer.from(rawBody, 'base64')
          : Buffer.from(rawBody, 'utf8');

        if (rawBuf.length > MAX_REPLAY_BODY_BYTES) {
          this.finalizeSlot(slot, FAIL_RESPONSE, 0);
          return;
        }

        const plainBuf = decompressResponseBody(rawBuf, encodings, {
          isJson: isJsonContentType(responseHeaders),
          base64Encoded: Boolean(bodyRes.base64Encoded),
        });
        if (!plainBuf || plainBuf.length > MAX_REPLAY_BODY_BYTES) {
          this.finalizeSlot(slot, FAIL_RESPONSE, 0);
          return;
        }

        bufferedBytes = plainBuf.length;
        bodyBase64 = plainBuf.toString('base64');
      }

      this.finalizeSlot(
        slot,
        {
          ok: true,
          responseCode,
          responseHeaders,
          bodyBase64,
          isJson: isJsonContentType(responseHeaders),
        },
        bufferedBytes,
      );
    } catch {
      this.finalizeSlot(slot, FAIL_RESPONSE, 0);
    } finally {
      await this.safeContinueResponse(port, requestId, responseErrorReason);
    }
  }
}
