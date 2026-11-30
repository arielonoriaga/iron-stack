export type SlotTimer = unknown;

export interface SlotClock {
  now(): number;
  schedule(fn: () => void, ms: number): SlotTimer;
  cancel(timer: SlotTimer): void;
}

export const PANE_SIDE = { leader: 'leader', follower: 'follower' } as const;
export type PaneSide = (typeof PANE_SIDE)[keyof typeof PANE_SIDE];

export const UNMATCHED_REASON = {
  noLeaderFlightByDeadline: 'no-leader-flight-by-deadline',
  followerWaitCap: 'follower-wait-cap',
  epochRestarted: 'epoch-restarted',
} as const;
export type UnmatchedReason = (typeof UNMATCHED_REASON)[keyof typeof UNMATCHED_REASON];

export const UNCLAIMED_CAUSE = {
  stale: 'stale',
  followerNavigated: 'follower-navigated',
  epochRestarted: 'epoch-restarted',
  capacity: 'capacity',
} as const;
export type UnclaimedCause = (typeof UNCLAIMED_CAUSE)[keyof typeof UNCLAIMED_CAUSE];

export type FollowerClaim<F> =
  | { readonly matched: true; readonly flight: F; readonly ordinal: number }
  | { readonly matched: false; readonly reason: UnmatchedReason; readonly ordinal: number };

export interface UnclaimedFlight<F> {
  readonly flight: F;
  readonly ordinal: number;
  readonly cause: UnclaimedCause;
}

export interface LeaderFollowerMatcherOptions<F> {
  clock: SlotClock;
  unclaimedFlightTtlMs: number;
  maxPendingPerSide: number;
  maxTrackedKeys: number;
  onUnclaimedFlight: (unclaimed: UnclaimedFlight<F>) => void;
}

interface PendingFlight<F> {
  readonly flight: F;
  readonly ordinal: number;
  readonly leaderDocument: number;
  readonly timer: SlotTimer;
}

interface PendingClaim<F> {
  readonly ordinal: number;
  readonly settle: (claim: FollowerClaim<F>) => void;
  readonly timer: SlotTimer;
}

interface KeyQueues<F> {
  readonly flights: PendingFlight<F>[];
  readonly claims: PendingClaim<F>[];
}

interface PairedNavigation {
  followerDocument: number;
  leaderCommitted: boolean;
  followerCommitted: boolean;
}

interface SoloLeaderCommit {
  readonly leaderDocument: number;
  readonly url: string;
}

export class LeaderFollowerMatcher<F> {
  private leaderDocument = 0;
  private followerDocument = 0;
  private readonly followerDocumentByLeaderDocument = new Map<number, number>([[0, 0]]);
  private pairedNavigation: PairedNavigation | null = null;
  private soloLeaderCommit: SoloLeaderCommit | null = null;
  private readonly queuesByKey = new Map<string, KeyQueues<F>>();
  private readonly ordinalsBySide = {
    [PANE_SIDE.leader]: new Map<string, number>(),
    [PANE_SIDE.follower]: new Map<string, number>(),
  };
  private pendingFlights = 0;
  private pendingClaims = 0;

  constructor(private readonly options: LeaderFollowerMatcherOptions<F>) {}

  trackedKeyCount(): number {
    return Math.max(this.ordinalsBySide.leader.size, this.ordinalsBySide.follower.size, this.queuesByKey.size);
  }

  trackedLeaderDocumentCount(): number {
    return this.followerDocumentByLeaderDocument.size;
  }

  recordLeader(key: string, flight: F): { ordinal: number } {
    const ordinal = this.nextOrdinal(PANE_SIDE.leader, key);
    const queues = this.queuesFor(key);
    const claim = this.pairedWithCurrentFollower(this.leaderDocument) ? queues.claims.shift() : undefined;
    if (claim) {
      this.options.clock.cancel(claim.timer);
      this.pendingClaims -= 1;
      this.dropKeyIfIdle(key);
      claim.settle({ matched: true, flight, ordinal: claim.ordinal });
      return { ordinal };
    }
    if (this.pendingFlights >= this.options.maxPendingPerSide) {
      this.expireOldestFlight();
    }
    const entry: PendingFlight<F> = {
      flight,
      ordinal,
      leaderDocument: this.leaderDocument,
      timer: this.options.clock.schedule(() => this.expireFlight(key, entry, UNCLAIMED_CAUSE.stale), this.options.unclaimedFlightTtlMs),
    };
    this.queuesFor(key).flights.push(entry);
    this.pendingFlights += 1;
    return { ordinal };
  }

  claimForFollower(key: string, deadlineMs: number): Promise<FollowerClaim<F>> {
    const ordinal = this.nextOrdinal(PANE_SIDE.follower, key);
    const flights = this.queuesByKey.get(key)?.flights;
    const index = flights?.findIndex((f) => this.pairedWithCurrentFollower(f.leaderDocument)) ?? -1;
    if (flights && index !== -1) {
      const [entry] = flights.splice(index, 1);
      this.options.clock.cancel(entry!.timer);
      this.pendingFlights -= 1;
      this.dropKeyIfIdle(key);
      return Promise.resolve({ matched: true, flight: entry!.flight, ordinal });
    }
    if (this.pendingClaims >= this.options.maxPendingPerSide) {
      return Promise.resolve({ matched: false, reason: UNMATCHED_REASON.followerWaitCap, ordinal });
    }
    return new Promise((settle) => {
      const claim: PendingClaim<F> = {
        ordinal,
        settle,
        timer: this.options.clock.schedule(() => {
          this.removeClaim(key, claim);
          settle({ matched: false, reason: UNMATCHED_REASON.noLeaderFlightByDeadline, ordinal });
        }, deadlineMs),
      };
      this.queuesFor(key).claims.push(claim);
      this.pendingClaims += 1;
    });
  }

  pairedNavigationStarted(alreadyCommitted: PaneSide | null): void {
    this.soloLeaderCommit = null;
    if (alreadyCommitted === PANE_SIDE.follower) {
      this.pairedNavigation = { followerDocument: this.followerDocument, leaderCommitted: false, followerCommitted: true };
      return;
    }
    const followerDocument = this.followerDocument + 1;
    this.pairedNavigation = { followerDocument, leaderCommitted: alreadyCommitted === PANE_SIDE.leader, followerCommitted: false };
    if (alreadyCommitted === PANE_SIDE.leader) {
      this.followerDocumentByLeaderDocument.set(this.leaderDocument, followerDocument);
    }
  }

  paneNavigated(side: PaneSide, url: string): void {
    if (side === PANE_SIDE.leader) {
      this.leaderNavigated(url);
    } else {
      this.followerNavigated(url);
    }
    if (this.pairedNavigation?.leaderCommitted && this.pairedNavigation.followerCommitted) {
      this.pairedNavigation = null;
    }
    this.pruneLeaderDocuments();
  }

  restart(): void {
    this.dropFlights(() => true, UNCLAIMED_CAUSE.epochRestarted);
    this.releaseClaims();
    this.queuesByKey.clear();
    this.ordinalsBySide.leader.clear();
    this.ordinalsBySide.follower.clear();
    this.leaderDocument = 0;
    this.followerDocument = 0;
    this.followerDocumentByLeaderDocument.clear();
    this.followerDocumentByLeaderDocument.set(0, 0);
    this.pairedNavigation = null;
    this.soloLeaderCommit = null;
  }

  private leaderNavigated(url: string): void {
    const previous = this.leaderDocument;
    this.leaderDocument += 1;
    const pair = this.pairedNavigation;
    if (pair && !pair.leaderCommitted) {
      pair.leaderCommitted = true;
      this.followerDocumentByLeaderDocument.set(this.leaderDocument, pair.followerDocument);
      this.soloLeaderCommit = null;
      this.dropFlights(
        (f) => this.followerDocumentByLeaderDocument.get(f.leaderDocument) === pair.followerDocument && f.leaderDocument !== this.leaderDocument,
        UNCLAIMED_CAUSE.followerNavigated,
      );
      return;
    }
    this.followerDocumentByLeaderDocument.set(
      this.leaderDocument,
      this.followerDocumentByLeaderDocument.get(previous) ?? this.followerDocument,
    );
    this.soloLeaderCommit = { leaderDocument: this.leaderDocument, url };
  }

  private followerNavigated(url: string): void {
    this.followerDocument += 1;
    this.releaseClaims();
    const pair = this.pairedNavigation;
    const solo = this.soloLeaderCommit;
    this.soloLeaderCommit = null;
    if (pair && !pair.followerCommitted) {
      pair.followerCommitted = true;
      this.retargetFollowerDocument(pair.followerDocument);
      pair.followerDocument = this.followerDocument;
    } else if (solo && solo.leaderDocument === this.leaderDocument && solo.url === url) {
      this.followerDocumentByLeaderDocument.set(this.leaderDocument, this.followerDocument);
    } else {
      this.followerDocumentByLeaderDocument.set(this.leaderDocument, this.followerDocument);
      this.dropFlights(() => true, UNCLAIMED_CAUSE.followerNavigated);
      return;
    }
    this.dropFlights((f) => !this.pairedWithCurrentFollower(f.leaderDocument), UNCLAIMED_CAUSE.followerNavigated);
  }

  private retargetFollowerDocument(expected: number): void {
    if (expected === this.followerDocument) return;
    for (const [leaderDocument, followerDocument] of this.followerDocumentByLeaderDocument) {
      if (followerDocument === expected) this.followerDocumentByLeaderDocument.set(leaderDocument, this.followerDocument);
    }
  }

  private pairedWithCurrentFollower(leaderDocument: number): boolean {
    return this.followerDocumentByLeaderDocument.get(leaderDocument) === this.followerDocument;
  }

  private pruneLeaderDocuments(): void {
    const live = new Set<number>([this.leaderDocument]);
    for (const queues of this.queuesByKey.values()) {
      for (const f of queues.flights) live.add(f.leaderDocument);
    }
    for (const leaderDocument of Array.from(this.followerDocumentByLeaderDocument.keys())) {
      if (!live.has(leaderDocument)) this.followerDocumentByLeaderDocument.delete(leaderDocument);
    }
  }

  private dropFlights(shouldDrop: (f: PendingFlight<F>) => boolean, cause: UnclaimedCause): void {
    const dropped: PendingFlight<F>[] = [];
    for (const [key, queues] of Array.from(this.queuesByKey)) {
      for (let i = queues.flights.length - 1; i >= 0; i -= 1) {
        if (shouldDrop(queues.flights[i]!)) dropped.unshift(...queues.flights.splice(i, 1));
      }
      this.dropKeyIfIdle(key);
    }
    this.pendingFlights -= dropped.length;
    for (const entry of dropped) {
      this.options.clock.cancel(entry.timer);
      this.options.onUnclaimedFlight({ flight: entry.flight, ordinal: entry.ordinal, cause });
    }
  }

  private releaseClaims(): void {
    const claims: PendingClaim<F>[] = [];
    for (const [key, queues] of Array.from(this.queuesByKey)) {
      claims.push(...queues.claims.splice(0));
      this.dropKeyIfIdle(key);
    }
    this.pendingClaims -= claims.length;
    for (const claim of claims) {
      this.options.clock.cancel(claim.timer);
      claim.settle({ matched: false, reason: UNMATCHED_REASON.epochRestarted, ordinal: claim.ordinal });
    }
  }

  private expireFlight(key: string, entry: PendingFlight<F>, cause: UnclaimedCause): void {
    const flights = this.queuesByKey.get(key)?.flights;
    const index = flights?.indexOf(entry) ?? -1;
    if (!flights || index === -1) return;
    flights.splice(index, 1);
    this.options.clock.cancel(entry.timer);
    this.pendingFlights -= 1;
    this.dropKeyIfIdle(key);
    this.options.onUnclaimedFlight({ flight: entry.flight, ordinal: entry.ordinal, cause });
  }

  private expireOldestFlight(): void {
    for (const [key, queues] of this.queuesByKey) {
      const oldest = queues.flights[0];
      if (oldest) {
        this.expireFlight(key, oldest, UNCLAIMED_CAUSE.capacity);
        return;
      }
    }
  }

  private removeClaim(key: string, claim: PendingClaim<F>): void {
    const claims = this.queuesByKey.get(key)?.claims;
    const index = claims?.indexOf(claim) ?? -1;
    if (!claims || index === -1) return;
    claims.splice(index, 1);
    this.pendingClaims -= 1;
    this.dropKeyIfIdle(key);
  }

  private queuesFor(key: string): KeyQueues<F> {
    let queues = this.queuesByKey.get(key);
    if (!queues) {
      queues = { flights: [], claims: [] };
      this.queuesByKey.set(key, queues);
    }
    return queues;
  }

  private dropKeyIfIdle(key: string): void {
    const queues = this.queuesByKey.get(key);
    if (queues && queues.flights.length === 0 && queues.claims.length === 0) {
      this.queuesByKey.delete(key);
    }
  }

  private nextOrdinal(side: PaneSide, key: string): number {
    const ordinals = this.ordinalsBySide[side];
    const previous = ordinals.get(key);
    if (previous === undefined && ordinals.size >= this.options.maxTrackedKeys) {
      const oldestKey = ordinals.keys().next().value;
      if (oldestKey !== undefined) ordinals.delete(oldestKey);
    }
    const ordinal = (previous ?? 0) + 1;
    ordinals.delete(key);
    ordinals.set(key, ordinal);
    return ordinal;
  }
}
