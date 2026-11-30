import { describe, expect, test } from 'bun:test';
import {
  REPLAY_ECHO_POINT_TOLERANCE_PX,
  ReplayEchoExpectations,
  parseReplayEchoSpec,
} from '../src/shared/replay-echo-expectations';

const CLICK_TOKEN = 'replay-click';
const KEY_TOKEN = 'replay-key';

describe('ReplayEchoExpectations', () => {
  test('a pointer echo matches only the dispatched point within tolerance', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(CLICK_TOKEN, { points: [{ x: 100, y: 200 }] });
    expect(echoes.tokenForPointer(100 + REPLAY_ECHO_POINT_TOLERANCE_PX, 200)).toBe(CLICK_TOKEN);
    expect(echoes.tokenForPointer(100 + REPLAY_ECHO_POINT_TOLERANCE_PX + 1, 200)).toBeUndefined();
    expect(echoes.tokenForPointer(40, 40)).toBeUndefined();
  });

  test('a point added after begin is matched, and nothing matches after end', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(CLICK_TOKEN, {});
    expect(echoes.tokenForPointer(10, 10)).toBeUndefined();
    echoes.addPoint(CLICK_TOKEN, { x: 10, y: 10 });
    expect(echoes.tokenForPointer(10, 10)).toBe(CLICK_TOKEN);
    echoes.end(CLICK_TOKEN);
    expect(echoes.tokenForPointer(10, 10)).toBeUndefined();
    expect(echoes.openCount()).toBe(0);
  });

  test('keys, text and scroll match only what the replay declared', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(KEY_TOKEN, { keys: [' ', 'Enter'], text: 'hello', scroll: true });
    expect(echoes.tokenForKey('Space')).toBe(KEY_TOKEN);
    expect(echoes.tokenForKey('Enter')).toBe(KEY_TOKEN);
    expect(echoes.tokenForKey('a')).toBeUndefined();
    expect(echoes.tokenForText('ell')).toBe(KEY_TOKEN);
    expect(echoes.tokenForText('x')).toBeUndefined();
    expect(echoes.tokenForText('')).toBeUndefined();
    expect(echoes.tokenForScroll()).toBe(KEY_TOKEN);
    expect(echoes.tokenForPointer(1, 1)).toBeUndefined();
  });

  test('an opaque replay matches every input class', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin('agent', { any: true });
    expect(echoes.tokenForPointer(5, 5)).toBe('agent');
    expect(echoes.tokenForKey('q')).toBe('agent');
    expect(echoes.tokenForText('q')).toBe('agent');
    expect(echoes.tokenForScroll()).toBe('agent');
  });

  test('open replays are bounded, evicting the oldest', () => {
    const echoes = new ReplayEchoExpectations();
    for (let i = 0; i < 65; i += 1) echoes.begin(`t${i}`, { keys: [`k${i}`] });
    expect(echoes.openCount()).toBe(64);
    expect(echoes.tokenForKey('k0')).toBeUndefined();
    expect(echoes.tokenForKey('k64')).toBe('t64');
  });

  test('parseReplayEchoSpec drops malformed fields', () => {
    expect(parseReplayEchoSpec(null)).toEqual({});
    expect(
      parseReplayEchoSpec({ points: [{ x: 1, y: 2 }, { x: 'a', y: 1 }, null], keys: ['a', 3], text: 5, scroll: 'yes', any: true }),
    ).toEqual({ points: [{ x: 1, y: 2 }], keys: ['a'], text: '', scroll: false, any: true });
  });
});
