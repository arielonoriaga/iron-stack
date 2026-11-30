export type SlotTimer = unknown;

export interface SlotClock {
  now(): number;
  schedule(fn: () => void, ms: number): SlotTimer;
  cancel(timer: SlotTimer): void;
}

export const SYSTEM_SLOT_CLOCK: SlotClock = {
  now: () => Date.now(),
  schedule: (fn, ms) => setTimeout(fn, ms),
  cancel: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
};

export const DEFAULT_STRUCTURAL_GRACE_MS = 1000;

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

export interface LeaderFollowerMatcherOptions<F, S = never> {
  clock: SlotClock;
  structurallyMatches?: (leader: S, follower: S) => boolean;
  structuralGraceMs?: number;
  unclaimedFlightTtlMs: number;
  maxPendingPerSide: number;
  maxTrackedKeys: number;
  onUnclaimedFlight: (unclaimed: UnclaimedFlight<F>) => void;
}

interface PendingFlight<F, S> {
  readonly flight: F;
  readonly ordinal: number;
  readonly leaderDocument: number;
  readonly timer: SlotTimer;
  readonly structural: S | undefined;
  readonly arrival: number;
  readonly bornAt: number;
}

interface PendingClaim<F, S> {
  readonly ordinal: number;
  readonly settle: (claim: FollowerClaim<F>) => void;
  readonly timer: SlotTimer;
  readonly structural: S | undefined;
  readonly arrival: number;
  readonly bornAt: number;
}

interface KeyQueues<F, S> {
  readonly flights: PendingFlight<F, S>[];
  readonly claims: PendingClaim<F, S>[];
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

export class LeaderFollowerMatcher<F, S = never> {
  private arrivals = 0;
  private leaderDocument = 0;
  private followerDocument = 0;
  private readonly followerDocumentByLeaderDocument = new Map<number, number>([[0, 0]]);
  private pairedNavigation: PairedNavigation | null = null;
  private soloLeaderCommit: SoloLeaderCommit | null = null;
  private readonly queuesByKey = new Map<string, KeyQueues<F, S>>();
  private readonly ordinalsBySide = {
    [PANE_SIDE.leader]: new Map<string, number>(),
    [PANE_SIDE.follower]: new Map<string, number>(),
  };
  private pendingFlights = 0;
  private pendingClaims = 0;

  constructor(private readonly options: LeaderFollowerMatcherOptions<F, S>) {}

  trackedKeyCount(): number {
    return Math.max(this.ordinalsBySide.leader.size, this.ordinalsBySide.follower.size, this.queuesByKey.size);
  }

  trackedLeaderDocumentCount(): number {
    return this.followerDocumentByLeaderDocument.size;
  }

  recordLeader(key: string, flight: F, structural?: S): { ordinal: number } {
    const ordinal = this.nextOrdinal(PANE_SIDE.leader, key);
    const pairedNow = this.pairedWithCurrentFollower(this.leaderDocument);
    const exact = pairedNow ? this.queuesFor(key).claims[0] : undefined;
    if (exact) {
      this.settleClaim(key, exact, flight);
      this.dropKeyIfIdle(key);
      return { ordinal };
    }
    if (this.pendingFlights >= this.options.maxPendingPerSide) {
      this.expireOldestFlight();
    }
    const entry: PendingFlight<F, S> = {
      flight,
      ordinal,
      leaderDocument: this.leaderDocument,
      timer: this.options.clock.schedule(() => this.expireFlight(key, entry, UNCLAIMED_CAUSE.stale), this.options.unclaimedFlightTtlMs),
      structural,
      arrival: this.nextArrival(),
      bornAt: this.options.clock.now(),
    };
    this.queuesFor(key).flights.push(entry);
    this.pendingFlights += 1;
    this.scheduleStructuralAttempt(structural, () => this.matchFlightStructurally(key, entry));
    return { ordinal };
  }

  claimForFollower(key: string, deadlineMs: number, structural?: S): Promise<FollowerClaim<F>> {
    const ordinal = this.nextOrdinal(PANE_SIDE.follower, key);
    const exact = this.queuesByKey.get(key)?.flights.find((f) => this.pairedWithCurrentFollower(f.leaderDocument));
    if (exact) {
      this.takeFlight(key, exact);
      return Promise.resolve({ matched: true, flight: exact.flight, ordinal });
    }
    if (this.pendingClaims >= this.options.maxPendingPerSide) {
      return Promise.resolve({ matched: false, reason: UNMATCHED_REASON.followerWaitCap, ordinal });
    }
    return new Promise((settle) => {
      const claim: PendingClaim<F, S> = {
        ordinal,
        structural,
        arrival: this.nextArrival(),
        bornAt: this.options.clock.now(),
        settle,
        timer: this.options.clock.schedule(() => {
          this.removeClaim(key, claim);
          settle({ matched: false, reason: UNMATCHED_REASON.noLeaderFlightByDeadline, ordinal });
        }, deadlineMs),
      };
      this.queuesFor(key).claims.push(claim);
      this.pendingClaims += 1;
      this.scheduleStructuralAttempt(structural, () => this.matchClaimStructurally(key, claim));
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

  private dropFlights(shouldDrop: (f: PendingFlight<F, S>) => boolean, cause: UnclaimedCause): void {
    const dropped: PendingFlight<F, S>[] = [];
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
    const claims: PendingClaim<F, S>[] = [];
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

  private nextArrival(): number {
    this.arrivals += 1;
    return this.arrivals;
  }

  private scheduleStructuralAttempt(structural: S | undefined, attempt: () => void): void {
    if (structural === undefined || !this.options.structurallyMatches) return;
    this.options.clock.schedule(attempt, this.structuralGraceMs());
  }

  private structuralGraceMs(): number {
    return this.options.structuralGraceMs ?? DEFAULT_STRUCTURAL_GRACE_MS;
  }

  private pastGrace(bornAt: number): boolean {
    return this.options.clock.now() - bornAt >= this.structuralGraceMs();
  }

  private matchFlightStructurally(key: string, entry: PendingFlight<F, S>): void {
    const matches = this.options.structurallyMatches;
    const leader = entry.structural;
    if (!matches || leader === undefined || !this.queuesByKey.get(key)?.flights.includes(entry)) return;
    if (!this.pairedWithCurrentFollower(entry.leaderDocument)) return;
    const waiting = this.oldestAcrossOtherKeys(key, (q) => q.claims, (c) =>
      c.structural !== undefined && this.pastGrace(c.bornAt) && matches(leader, c.structural),
    );
    if (!waiting) return;
    this.takeFlight(key, entry);
    this.settleClaim(waiting.key, waiting.item, entry.flight);
  }

  private matchClaimStructurally(key: string, claim: PendingClaim<F, S>): void {
    const matches = this.options.structurallyMatches;
    const follower = claim.structural;
    if (!matches || follower === undefined || !this.queuesByKey.get(key)?.claims.includes(claim)) return;
    const available = this.oldestAcrossOtherKeys(key, (q) => q.flights, (f) =>
      f.structural !== undefined &&
      this.pastGrace(f.bornAt) &&
      this.pairedWithCurrentFollower(f.leaderDocument) &&
      matches(f.structural, follower),
    );
    if (!available) return;
    this.takeFlight(available.key, available.item);
    this.settleClaim(key, claim, available.item.flight);
  }

  private settleClaim(key: string, claim: PendingClaim<F, S>, flight: F): void {
    this.removeClaim(key, claim);
    this.options.clock.cancel(claim.timer);
    claim.settle({ matched: true, flight, ordinal: claim.ordinal });
  }

  private oldestAcrossOtherKeys<E extends { readonly arrival: number }>(
    exceptKey: string,
    pick: (queues: KeyQueues<F, S>) => readonly E[],
    eligible: (item: E) => boolean,
  ): { key: string; item: E } | undefined {
    let best: { key: string; item: E } | undefined;
    for (const [key, queues] of this.queuesByKey) {
      if (key === exceptKey) continue;
      for (const item of pick(queues)) {
        if (eligible(item) && (!best || item.arrival < best.item.arrival)) best = { key, item };
      }
    }
    return best;
  }

  private takeFlight(key: string, entry: PendingFlight<F, S>): boolean {
    const flights = this.queuesByKey.get(key)?.flights;
    const index = flights?.indexOf(entry) ?? -1;
    if (!flights || index === -1) return false;
    flights.splice(index, 1);
    this.options.clock.cancel(entry.timer);
    this.pendingFlights -= 1;
    this.dropKeyIfIdle(key);
    return true;
  }

  private expireFlight(key: string, entry: PendingFlight<F, S>, cause: UnclaimedCause): void {
    if (!this.takeFlight(key, entry)) return;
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

  private removeClaim(key: string, claim: PendingClaim<F, S>): void {
    const claims = this.queuesByKey.get(key)?.claims;
    const index = claims?.indexOf(claim) ?? -1;
    if (!claims || index === -1) return;
    claims.splice(index, 1);
    this.pendingClaims -= 1;
    this.dropKeyIfIdle(key);
  }

  private queuesFor(key: string): KeyQueues<F, S> {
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
