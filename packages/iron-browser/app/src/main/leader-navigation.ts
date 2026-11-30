import { DEDUP_MODE, type DedupMode, type ViewportRole } from '../shared/types';

export const NAV_SYNC = {
  pushToPairedPane: 'push-to-paired-pane',
  pullFollowerBackToLeader: 'pull-follower-back-to-leader',
  leaveFollowerAlone: 'leave-follower-alone',
} as const;

export type NavSyncAction = (typeof NAV_SYNC)[keyof typeof NAV_SYNC];

export interface PaneNavigation {
  readonly dedupMode: DedupMode;
  readonly leaderRole: ViewportRole;
  readonly sourceRole: ViewportRole;
  readonly isInPage: boolean;
}

export function navigationSyncAction(nav: PaneNavigation): NavSyncAction {
  if (nav.dedupMode !== DEDUP_MODE.leader || nav.sourceRole === nav.leaderRole) return NAV_SYNC.pushToPairedPane;
  return nav.isInPage ? NAV_SYNC.pullFollowerBackToLeader : NAV_SYNC.leaveFollowerAlone;
}

export function reconcileMayMovePane(dedupMode: DedupMode, leaderRole: ViewportRole, paneToMove: ViewportRole): boolean {
  return dedupMode !== DEDUP_MODE.leader || paneToMove !== leaderRole;
}

export function leaderOwnsFollowerAuth(dedupMode: DedupMode): boolean {
  return dedupMode === DEDUP_MODE.leader;
}

export const FOLLOWER_PULLBACK_LIMIT = { maxAttemptsPerLeaderUrl: 2, windowMs: 10_000 } as const;

interface PullbackAttempts {
  readonly leaderUrl: string;
  readonly firstAt: number;
  count: number;
}

export class FollowerPullbackLimiter {
  private readonly attempts = new Map<string, PullbackAttempts>();

  constructor(private readonly now: () => number = Date.now) {}

  tryAcquire(tabId: string, leaderUrl: string): boolean {
    const at = this.now();
    const previous = this.attempts.get(tabId);
    if (!previous || previous.leaderUrl !== leaderUrl || at - previous.firstAt > FOLLOWER_PULLBACK_LIMIT.windowMs) {
      this.attempts.set(tabId, { leaderUrl, firstAt: at, count: 1 });
      return true;
    }
    if (previous.count >= FOLLOWER_PULLBACK_LIMIT.maxAttemptsPerLeaderUrl) return false;
    previous.count += 1;
    return true;
  }

  forget(tabId: string): void {
    this.attempts.delete(tabId);
  }
}
