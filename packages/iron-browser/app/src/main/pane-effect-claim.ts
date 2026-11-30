import { DEDUP_MODE, type TabDedupReplication } from '../shared/types';
import { FOLLOWER_POLICY } from './request-dedup';

export const PANE_EFFECT_SIDE = { leader: 'leader', follower: 'follower' } as const;
export type PaneEffectSide = (typeof PANE_EFFECT_SIDE)[keyof typeof PANE_EFFECT_SIDE];

export function paneEffectAllowed(
  replication: Pick<TabDedupReplication, 'mode' | 'followerPolicy'>,
  side: PaneEffectSide,
  windowClaimAllowed: boolean,
): boolean {
  if (replication.mode !== DEDUP_MODE.leader) return windowClaimAllowed;
  if (side === PANE_EFFECT_SIDE.leader) return true;
  return replication.followerPolicy === FOLLOWER_POLICY.failOpen && windowClaimAllowed;
}
