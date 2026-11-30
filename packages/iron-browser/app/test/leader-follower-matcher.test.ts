import { describe, expect, test } from 'bun:test';
import {
  DEFAULT_STRUCTURAL_GRACE_MS,
  LeaderFollowerMatcher,
  PANE_SIDE,
  type FollowerClaim,
  type PaneSide,
  type UnclaimedCause,
  type UnclaimedFlight,
  type UnmatchedReason,
} from '../src/main/leader-follower-matcher';
import { ManualSlotClock } from './manual-slot-clock';

const DEADLINE_MS = 8000;

function rig(overrides: { maxPendingPerSide?: number; maxTrackedKeys?: number } = {}) {
  const clock = new ManualSlotClock();
  const unclaimed: Array<UnclaimedFlight<string>> = [];
  const matcher = new LeaderFollowerMatcher<string>({
    clock,
    unclaimedFlightTtlMs: DEADLINE_MS,
    maxPendingPerSide: overrides.maxPendingPerSide ?? 8,
    maxTrackedKeys: overrides.maxTrackedKeys ?? 8,
    onUnclaimedFlight: (u) => unclaimed.push(u),
  });
  const claims: Array<FollowerClaim<string>> = [];
  const claim = (key: string) => {
    void matcher.claimForFollower(key, DEADLINE_MS).then((c) => claims.push(c));
  };
  const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
  return { clock, matcher, unclaimed, claims, claim, settle };
}

type Step =
  | { leader: string; flight: string }
  | { follower: string }
  | { advance: number }
  | { navigate: PaneSide; url?: string }
  | { pair: PaneSide | null }
  | { restart: true };

interface Row {
  name: string;
  steps: Step[];
  claims: Array<string | { unmatched: UnmatchedReason }>;
  unclaimed: Array<{ flight: string; cause: UnclaimedCause }>;
}

const SKEW_MS = 3500;

const ROWS: Row[] = [
  {
    name: 'follower after leader takes the leader flights in order',
    steps: [{ leader: 'k', flight: 'a' }, { leader: 'k', flight: 'b' }, { follower: 'k' }, { follower: 'k' }],
    claims: ['a', 'b'],
    unclaimed: [],
  },
  {
    name: 'a waiting follower is answered by the next leader flight of its key only',
    steps: [{ follower: 'k' }, { leader: 'other', flight: 'x' }, { leader: 'k', flight: 'a' }],
    claims: ['a'],
    unclaimed: [],
  },
  {
    name: 'a follower without a leader flight is unmatched at its deadline',
    steps: [{ follower: 'k' }, { advance: DEADLINE_MS }],
    claims: [{ unmatched: 'no-leader-flight-by-deadline' }],
    unclaimed: [],
  },
  {
    name: 'an unclaimed leader flight goes stale and the next flight answers the follower',
    steps: [{ leader: 'k', flight: 'stale' }, { advance: DEADLINE_MS }, { leader: 'k', flight: 'fresh' }, { follower: 'k' }],
    claims: ['fresh'],
    unclaimed: [{ flight: 'stale', cause: 'stale' }],
  },
  {
    name: 'a follower-only navigation drops earlier leader flights',
    steps: [{ leader: 'k', flight: 'old' }, { navigate: PANE_SIDE.follower, url: '/a' }, { follower: 'k' }, { advance: DEADLINE_MS }],
    claims: [{ unmatched: 'no-leader-flight-by-deadline' }],
    unclaimed: [{ flight: 'old', cause: 'follower-navigated' }],
  },
  {
    name: 'a leader-only navigation keeps its flight for the lagging follower document',
    steps: [{ leader: 'k', flight: 'submit' }, { navigate: PANE_SIDE.leader, url: '/done' }, { advance: 300 }, { follower: 'k' }],
    claims: ['submit'],
    unclaimed: [],
  },
  {
    name: 'a leader-only reload pairs its new document with the unchanged follower',
    steps: [{ follower: 'k' }, { navigate: PANE_SIDE.leader }, { leader: 'k', flight: 'new' }],
    claims: ['new'],
    unclaimed: [],
  },
  {
    name: 'a paired navigation committed by the leader 3.5 s before the follower keeps the load flight',
    steps: [{ pair: null }, { navigate: PANE_SIDE.leader, url: '/p' }, { leader: 'k', flight: 'init' }, { advance: SKEW_MS }, { navigate: PANE_SIDE.follower, url: '/p?m=1' }, { follower: 'k' }],
    claims: ['init'],
    unclaimed: [],
  },
  {
    name: 'a paired navigation committed by the follower 3.5 s before the leader answers the waiting follower',
    steps: [{ pair: null }, { navigate: PANE_SIDE.follower, url: '/p?m=1' }, { follower: 'k' }, { advance: SKEW_MS }, { navigate: PANE_SIDE.leader, url: '/p' }, { leader: 'k', flight: 'init' }],
    claims: ['init'],
    unclaimed: [],
  },
  {
    name: 'a follower mirrored onto the committed leader document pairs with it after any delay',
    steps: [{ navigate: PANE_SIDE.leader, url: '/x' }, { leader: 'k', flight: 'init' }, { pair: PANE_SIDE.leader }, { advance: SKEW_MS }, { navigate: PANE_SIDE.follower, url: '/y' }, { follower: 'k' }],
    claims: ['init'],
    unclaimed: [],
  },
  {
    name: 'the old follower document still claims leader flights recorded before a paired leader commit',
    steps: [{ pair: null }, { leader: 'k', flight: 'old-doc' }, { navigate: PANE_SIDE.leader }, { follower: 'k' }],
    claims: ['old-doc'],
    unclaimed: [],
  },
  {
    name: 'a follower request from its new document never claims a pre-navigation leader flight',
    steps: [{ leader: 'k', flight: 'old' }, { pair: null }, { navigate: PANE_SIDE.leader }, { navigate: PANE_SIDE.follower }, { follower: 'k' }, { advance: DEADLINE_MS }],
    claims: [{ unmatched: 'no-leader-flight-by-deadline' }],
    unclaimed: [{ flight: 'old', cause: 'follower-navigated' }],
  },
  {
    name: 'both panes navigating on their own to the same URL join regardless of skew',
    steps: [{ navigate: PANE_SIDE.leader, url: '/done' }, { leader: 'k', flight: 'load' }, { advance: SKEW_MS }, { navigate: PANE_SIDE.follower, url: '/done' }, { follower: 'k' }],
    claims: ['load'],
    unclaimed: [],
  },
  {
    name: 'a follower navigating on its own to another URL drops the leader flights',
    steps: [{ navigate: PANE_SIDE.leader, url: '/a' }, { leader: 'k', flight: 'load' }, { navigate: PANE_SIDE.follower, url: '/b' }, { follower: 'k' }, { advance: DEADLINE_MS }],
    claims: [{ unmatched: 'no-leader-flight-by-deadline' }],
    unclaimed: [{ flight: 'load', cause: 'follower-navigated' }],
  },
  {
    name: 'a follower navigation releases its waiting requests',
    steps: [{ follower: 'k' }, { navigate: PANE_SIDE.follower }, { leader: 'k', flight: 'next' }, { follower: 'k' }],
    claims: [{ unmatched: 'epoch-restarted' }, 'next'],
    unclaimed: [],
  },
  {
    name: 'restart releases followers and drops flights',
    steps: [{ leader: 'a', flight: 'x' }, { follower: 'b' }, { restart: true }],
    claims: [{ unmatched: 'epoch-restarted' }],
    unclaimed: [{ flight: 'x', cause: 'epoch-restarted' }],
  },
];

describe('LeaderFollowerMatcher (src/main/leader-follower-matcher.ts)', () => {
  for (const row of ROWS) {
    test(row.name, async () => {
      const { clock, matcher, unclaimed, claims, claim, settle } = rig();
      for (const step of row.steps) {
        if ('leader' in step) matcher.recordLeader(step.leader, step.flight);
        else if ('follower' in step) claim(step.follower);
        else if ('advance' in step) clock.advance(step.advance);
        else if ('navigate' in step) matcher.paneNavigated(step.navigate, step.url ?? '');
        else if ('pair' in step) matcher.pairedNavigationStarted(step.pair);
        else matcher.restart();
        await settle();
      }
      expect(claims.map((c) => (c.matched ? c.flight : { unmatched: c.reason }))).toEqual(row.claims);
      expect(unclaimed.map((u) => ({ flight: u.flight, cause: u.cause }))).toEqual(row.unclaimed);
    });
  }

  test('leader documents without pending flights are not retained across navigations', () => {
    const { matcher } = rig();
    for (let i = 0; i < 50; i += 1) matcher.paneNavigated(PANE_SIDE.leader, '/n' + i);
    expect(matcher.trackedLeaderDocumentCount()).toBe(1);
  });

  test('pending flights and waiting followers are capped per side', async () => {
    const { matcher, unclaimed, claims, claim, settle } = rig({ maxPendingPerSide: 2 });
    matcher.recordLeader('a', '1');
    matcher.recordLeader('b', '2');
    matcher.recordLeader('c', '3');
    expect(unclaimed.map((u) => [u.flight, u.cause])).toEqual([['1', 'capacity']]);
    matcher.restart();
    claim('x');
    claim('y');
    claim('z');
    await settle();
    expect(claims.map((c) => (c.matched ? c.flight : c.reason))).toEqual(['follower-wait-cap']);
  });

  test('occurrence ordinals stay bounded by maxTrackedKeys and are cleared per epoch', async () => {
    const { matcher } = rig({ maxTrackedKeys: 3 });
    for (let i = 0; i < 50; i += 1) {
      matcher.recordLeader('key-' + i, 'f' + i);
      void matcher.claimForFollower('key-' + i, DEADLINE_MS);
    }
    expect(matcher.trackedKeyCount()).toBe(3);
    matcher.restart();
    expect(matcher.trackedKeyCount()).toBe(0);
  });
});

describe('structural fallback (P4)', () => {
  const sameFamily = (leader: string, follower: string) => leader.split(':')[0] === follower.split(':')[0];
  const GRACE = DEFAULT_STRUCTURAL_GRACE_MS;

  function structuralRig() {
    const clock = new ManualSlotClock();
    const matcher = new LeaderFollowerMatcher<string, string>({
      clock,
      unclaimedFlightTtlMs: DEADLINE_MS,
      maxPendingPerSide: 8,
      maxTrackedKeys: 8,
      onUnclaimedFlight: () => undefined,
      structurallyMatches: sameFamily,
    });
    const flightOf = (claim: FollowerClaim<string>) => (claim.matched ? claim.flight : claim.reason);
    return { clock, matcher, flightOf };
  }

  test('after the grace period a follower request with a different key claims the oldest structurally matching flight', async () => {
    const { clock, matcher, flightOf } = structuralRig();
    matcher.recordLeader('bet#n1', 'L1', 'bet:n1');
    matcher.recordLeader('bet#n2', 'L2', 'bet:n2');
    matcher.recordLeader('cashout#n3', 'L3', 'cashout:n3');
    const first = matcher.claimForFollower('bet#f1', DEADLINE_MS, 'bet:f1');
    const second = matcher.claimForFollower('bet#f2', DEADLINE_MS, 'bet:f2');
    clock.advance(GRACE);
    expect([flightOf(await first), flightOf(await second)]).toEqual(['L1', 'L2']);
  });

  test('an exact key always wins over an older structural candidate', async () => {
    const { matcher, flightOf } = structuralRig();
    matcher.recordLeader('bet#n1', 'L1', 'bet:n1');
    matcher.recordLeader('bet#same', 'L2', 'bet:same');
    expect(flightOf(await matcher.claimForFollower('bet#same', DEADLINE_MS, 'bet:same'))).toBe('L2');
  });

  test('a waiting follower is answered by a later structurally matching leader flight once it has had its grace', async () => {
    const { clock, matcher, flightOf } = structuralRig();
    const waiting = matcher.claimForFollower('bet#f1', DEADLINE_MS, 'bet:f1');
    matcher.recordLeader('cashout#n0', 'L0', 'cashout:n0');
    matcher.recordLeader('bet#n1', 'L1', 'bet:n1');
    clock.advance(GRACE);
    expect(flightOf(await waiting)).toBe('L1');
  });

  test('a follower-only request never steals a flight whose exact twin arrives within the grace period', async () => {
    const { clock, matcher, flightOf } = structuralRig();
    matcher.recordLeader('bet#n1', 'L-bet', 'bet:n1');
    const followerOnly = matcher.claimForFollower('bet#ping', DEADLINE_MS, 'bet:ping');
    clock.advance(GRACE / 5);
    const twin = matcher.claimForFollower('bet#n1', DEADLINE_MS, 'bet:n1');
    clock.advance(DEADLINE_MS);
    expect(flightOf(await twin)).toBe('L-bet');
    expect(flightOf(await followerOnly)).toBe('no-leader-flight-by-deadline');
  });

  test('a waiting follower is not answered by a different leader flight while its exact twin is still on the way', async () => {
    const { clock, matcher, flightOf } = structuralRig();
    const waitingA = matcher.claimForFollower('bet#a', DEADLINE_MS, 'bet:a');
    matcher.recordLeader('bet#b', 'L-b', 'bet:b');
    clock.advance(GRACE / 5);
    matcher.recordLeader('bet#a', 'L-a', 'bet:a');
    clock.advance(GRACE);
    expect(flightOf(await waitingA)).toBe('L-a');
  });

  test('without structural identities the matcher stays exact-only', async () => {
    const { clock, matcher } = structuralRig();
    matcher.recordLeader('bet#n1', 'L1');
    const waiting = matcher.claimForFollower('bet#f1', DEADLINE_MS, 'bet:f1');
    clock.advance(DEADLINE_MS + 1);
    expect((await waiting).matched).toBe(false);
  });
});
