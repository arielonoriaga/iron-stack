import { LeaderFollowerMatcher, type SlotClock, type SlotTimer, type UnmatchedReason } from './leader-follower-matcher';
import { FOLLOWER_POLICY, type LeaderReplication } from './request-dedup';

export const WS_FRAME_VERDICT = { satisfied: 'satisfied', send: 'send', drop: 'drop' } as const;

export type WsFollowerFrameDecision =
  | { readonly verdict: typeof WS_FRAME_VERDICT.satisfied; readonly ordinal: number }
  | {
      readonly verdict: typeof WS_FRAME_VERDICT.send | typeof WS_FRAME_VERDICT.drop;
      readonly ordinal: number;
      readonly reason: UnmatchedReason;
    };

const MAX_PENDING_FRAMES_PER_SIDE = 256;
const MAX_TRACKED_FRAME_KEYS = 1024;

export class WsLeaderFrameGate {
  private readonly matchers = new Map<string, LeaderFollowerMatcher<true>>();

  constructor(private readonly clock: SlotClock) {}

  recordLeaderFrame(channelId: string, frameKey: string, replication: LeaderReplication): void {
    this.matcherFor(channelId, replication).recordLeader(frameKey, true);
  }

  async decideFollowerFrame(
    channelId: string,
    frameKey: string,
    replication: LeaderReplication,
  ): Promise<WsFollowerFrameDecision> {
    const claim = await this.matcherFor(channelId, replication).claimForFollower(frameKey, replication.followerDeadlineMs);
    if (claim.matched) return { verdict: WS_FRAME_VERDICT.satisfied, ordinal: claim.ordinal };
    const verdict = replication.followerPolicy === FOLLOWER_POLICY.failOpen ? WS_FRAME_VERDICT.send : WS_FRAME_VERDICT.drop;
    return { verdict, ordinal: claim.ordinal, reason: claim.reason };
  }

  releaseChannel(channelId: string): void {
    const matcher = this.matchers.get(channelId);
    if (!matcher) return;
    this.matchers.delete(channelId);
    matcher.restart();
  }

  trackedChannelCount(): number {
    return this.matchers.size;
  }

  private matcherFor(channelId: string, replication: LeaderReplication): LeaderFollowerMatcher<true> {
    let matcher = this.matchers.get(channelId);
    if (!matcher) {
      matcher = new LeaderFollowerMatcher<true>({
        clock: this.clock,
        unclaimedFlightTtlMs: replication.followerDeadlineMs,
        maxPendingPerSide: MAX_PENDING_FRAMES_PER_SIDE,
        maxTrackedKeys: MAX_TRACKED_FRAME_KEYS,
        onUnclaimedFlight: () => undefined,
      });
      this.matchers.set(channelId, matcher);
    }
    return matcher;
  }
}

export interface FollowerOpenTarget {
  readonly tabId: string;
  readonly wcId: number;
  readonly channelKey: string;
  readonly clusterKey: string | null;
}

interface ParkedFollowerOpen extends FollowerOpenTarget {
  readonly timer: SlotTimer;
  readonly retry: () => void;
}

export class FollowerOpenParking {
  private readonly parked = new Map<string, ParkedFollowerOpen>();
  private readonly waitStartedAt = new Map<string, { readonly target: FollowerOpenTarget; readonly at: number }>();
  private readonly allowedWithoutLeader = new Map<string, FollowerOpenTarget>();

  constructor(private readonly clock: SlotClock) {}

  park(sockKey: string, target: FollowerOpenTarget, deadlineMs: number, retry: () => void, onDeadline: () => void): void {
    this.cancelTimer(sockKey);
    const now = this.clock.now();
    const startedAt = this.waitStartedAt.get(sockKey)?.at ?? now;
    this.waitStartedAt.set(sockKey, { target, at: startedAt });
    const timer = this.clock.schedule(() => {
      if (!this.parked.has(sockKey)) return;
      this.forget(sockKey);
      onDeadline();
    }, Math.max(0, startedAt + deadlineMs - now));
    this.parked.set(sockKey, { ...target, timer, retry });
  }

  allowWithoutLeaderOnce(sockKey: string, target: FollowerOpenTarget): void {
    this.allowedWithoutLeader.set(sockKey, target);
  }

  consumeAllowedWithoutLeader(sockKey: string): boolean {
    return this.allowedWithoutLeader.delete(sockKey);
  }

  settled(sockKey: string): void {
    this.forget(sockKey);
  }

  resumeFor(tabId: string, channelKey: string, clusterKey: string | null): void {
    for (const [sockKey, parked] of Array.from(this.parked)) {
      if (parked.tabId !== tabId) continue;
      const sameCluster = clusterKey !== null && parked.clusterKey === clusterKey;
      if (parked.channelKey !== channelKey && !sameCluster) continue;
      this.cancelTimer(sockKey);
      parked.retry();
    }
  }

  forget(sockKey: string): void {
    this.cancelTimer(sockKey);
    this.waitStartedAt.delete(sockKey);
    this.allowedWithoutLeader.delete(sockKey);
  }

  drop(shouldDrop: (target: FollowerOpenTarget) => boolean): void {
    const keys = new Set<string>();
    for (const [sockKey, entry] of this.waitStartedAt) if (shouldDrop(entry.target)) keys.add(sockKey);
    for (const [sockKey, target] of this.allowedWithoutLeader) if (shouldDrop(target)) keys.add(sockKey);
    for (const sockKey of keys) this.forget(sockKey);
  }

  trackedCount(): number {
    return this.waitStartedAt.size + this.allowedWithoutLeader.size;
  }

  private cancelTimer(sockKey: string): void {
    const parked = this.parked.get(sockKey);
    if (!parked) return;
    this.clock.cancel(parked.timer);
    this.parked.delete(sockKey);
  }
}
