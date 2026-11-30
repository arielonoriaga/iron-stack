import { describe, expect, test } from 'bun:test';
import { leaderOwnsFollowerAuth, NAV_SYNC, navigationSyncAction, reconcileMayMovePane } from '../src/main/leader-navigation';
import { DEDUP_MODE } from '../src/shared/types';

const LEADER = 'landscape' as const;
const FOLLOWER = 'portrait' as const;

describe('leader-mode navigation rules', () => {
  test('symmetric mode keeps syncing both directions', () => {
    for (const sourceRole of [LEADER, FOLLOWER]) {
      for (const isInPage of [true, false]) {
        expect(navigationSyncAction({ dedupMode: DEDUP_MODE.symmetric, leaderRole: LEADER, sourceRole, isInPage })).toBe(
          NAV_SYNC.pushToPairedPane,
        );
      }
    }
  });

  test('in leader mode the leader drives the follower, never the other way round', () => {
    const leaderMode = { dedupMode: DEDUP_MODE.leader, leaderRole: LEADER };
    expect(navigationSyncAction({ ...leaderMode, sourceRole: LEADER, isInPage: true })).toBe(NAV_SYNC.pushToPairedPane);
    expect(navigationSyncAction({ ...leaderMode, sourceRole: LEADER, isInPage: false })).toBe(NAV_SYNC.pushToPairedPane);
    expect(navigationSyncAction({ ...leaderMode, sourceRole: FOLLOWER, isInPage: true })).toBe(NAV_SYNC.pullFollowerBackToLeader);
    expect(navigationSyncAction({ ...leaderMode, sourceRole: FOLLOWER, isInPage: false })).toBe(NAV_SYNC.leaveFollowerAlone);
  });

  test('reconciles move only the follower in leader mode, and auth reloads are left to the leader', () => {
    expect(reconcileMayMovePane(DEDUP_MODE.leader, LEADER, LEADER)).toBe(false);
    expect(reconcileMayMovePane(DEDUP_MODE.leader, LEADER, FOLLOWER)).toBe(true);
    expect(reconcileMayMovePane(DEDUP_MODE.symmetric, LEADER, LEADER)).toBe(true);
    expect(leaderOwnsFollowerAuth(DEDUP_MODE.leader)).toBe(true);
    expect(leaderOwnsFollowerAuth(DEDUP_MODE.symmetric)).toBe(false);
  });
});
