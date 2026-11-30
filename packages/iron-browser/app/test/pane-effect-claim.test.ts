import { expect, test } from 'bun:test';
import { PANE_EFFECT_SIDE, paneEffectAllowed } from '../src/main/pane-effect-claim';
import { FOLLOWER_POLICY } from '../src/main/request-dedup';
import { DEDUP_MODE } from '../src/shared/types';

const leaderMode = (followerPolicy: (typeof FOLLOWER_POLICY)[keyof typeof FOLLOWER_POLICY]) => ({ mode: DEDUP_MODE.leader, followerPolicy });
const symmetric = { mode: DEDUP_MODE.symmetric, followerPolicy: FOLLOWER_POLICY.failClosed };

test('symmetric mode keeps the first-claim time window for both panes', () => {
  for (const side of [PANE_EFFECT_SIDE.leader, PANE_EFFECT_SIDE.follower]) {
    expect(paneEffectAllowed(symmetric, side, true)).toBe(true);
    expect(paneEffectAllowed(symmetric, side, false)).toBe(false);
  }
});

test('in leader mode the leader pane always opens popups and downloads', () => {
  for (const policy of [FOLLOWER_POLICY.failClosed, FOLLOWER_POLICY.failOpen]) {
    expect(paneEffectAllowed(leaderMode(policy), PANE_EFFECT_SIDE.leader, false)).toBe(true);
  }
});

test('in leader mode the follower pane is denied under fail-closed and window-claimed under fail-open', () => {
  expect(paneEffectAllowed(leaderMode(FOLLOWER_POLICY.failClosed), PANE_EFFECT_SIDE.follower, true)).toBe(false);
  expect(paneEffectAllowed(leaderMode(FOLLOWER_POLICY.failOpen), PANE_EFFECT_SIDE.follower, true)).toBe(true);
  expect(paneEffectAllowed(leaderMode(FOLLOWER_POLICY.failOpen), PANE_EFFECT_SIDE.follower, false)).toBe(false);
});
