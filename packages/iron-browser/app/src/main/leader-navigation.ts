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
