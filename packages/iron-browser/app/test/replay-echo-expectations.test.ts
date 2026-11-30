import { describe, expect, test } from 'bun:test';
import {
  REPLAY_ECHO_POINT_TOLERANCE_PX,
  ReplayEchoExpectations,
  parseReplayEchoSpec,
  replayKeyId,
  replayPointTolerancePx,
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

  test('the point tolerance grows with the rounding error of a scaled pane', () => {
    expect(replayPointTolerancePx(undefined)).toBe(REPLAY_ECHO_POINT_TOLERANCE_PX);
    expect(replayPointTolerancePx(1)).toBe(REPLAY_ECHO_POINT_TOLERANCE_PX);
    expect(replayPointTolerancePx(0.25)).toBe(3);
    expect(replayPointTolerancePx(0.1)).toBe(6);
    const echoes = new ReplayEchoExpectations();
    echoes.begin(CLICK_TOKEN, { points: [{ x: 100, y: 100 }], scale: 0.1 });
    expect(echoes.tokenForPointer(105.5, 100)).toBe(CLICK_TOKEN);
    expect(echoes.tokenForPointer(107, 100)).toBeUndefined();
  });

  test('a released point is consumed, so a later press at the same point is real input', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(CLICK_TOKEN, { points: [{ x: 10, y: 10 }] });
    expect(echoes.tokenForPointer(10, 10)).toBe(CLICK_TOKEN);
    expect(echoes.tokenForPointer(10, 10, true)).toBe(CLICK_TOKEN);
    expect(echoes.tokenForPointer(10, 10)).toBeUndefined();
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

  test('keys match only with the same modifiers', () => {
    expect(replayKeyId(' ')).toBe('Space');
    expect(replayKeyId('a', ['ctrl'])).toBe('control+a');
    expect(replayKeyId('A', ['shift', 'Meta', 'alt'])).toBe('alt+meta+shift+A');
    const echoes = new ReplayEchoExpectations();
    echoes.begin(KEY_TOKEN, { keys: [replayKeyId('a', ['control']), replayKeyId(' ')] });
    expect(echoes.tokenForKey(replayKeyId('a', ['control']))).toBe(KEY_TOKEN);
    expect(echoes.tokenForKey(replayKeyId('a'))).toBeUndefined();
    expect(echoes.tokenForKey(replayKeyId(' '))).toBe(KEY_TOKEN);
  });

  test('text matches only the exact replayed string, once', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(KEY_TOKEN, { texts: ['l', 'hello'] });
    expect(echoes.tokenForText('e')).toBeUndefined();
    expect(echoes.tokenForText('hello')).toBe(KEY_TOKEN);
    expect(echoes.tokenForText('hello')).toBeUndefined();
    expect(echoes.tokenForText('l')).toBe(KEY_TOKEN);
    expect(echoes.tokenForText('l')).toBeUndefined();
  });

  test('scroll matches only a replay that declared it, and an opaque replay matches everything', () => {
    const echoes = new ReplayEchoExpectations();
    echoes.begin(CLICK_TOKEN, { points: [{ x: 1, y: 1 }] });
    expect(echoes.tokenForScroll()).toBeUndefined();
    echoes.begin('agent', { any: true });
    expect(echoes.tokenForScroll()).toBe('agent');
    expect(echoes.tokenForPointer(500, 500)).toBe('agent');
    expect(echoes.tokenForKey('q')).toBe('agent');
    expect(echoes.tokenForText('q')).toBe('agent');
  });

  test('open replays are bounded, evicting the oldest', () => {
    const echoes = new ReplayEchoExpectations();
    for (let i = 0; i < 257; i += 1) echoes.begin(`t${i}`, { keys: [`k${i}`] });
    expect(echoes.openCount()).toBe(256);
    expect(echoes.tokenForKey('k0')).toBeUndefined();
    expect(echoes.tokenForKey('k256')).toBe('t256');
  });

  test('parseReplayEchoSpec drops malformed fields', () => {
    expect(parseReplayEchoSpec(null)).toEqual({});
    expect(
      parseReplayEchoSpec({
        points: [{ x: 1, y: 2 }, { x: 'a', y: 1 }, null],
        keys: ['a', 3],
        texts: ['', 'ok', 5],
        scroll: 'yes',
        any: true,
        scale: -1,
      }),
    ).toEqual({ points: [{ x: 1, y: 2 }], keys: ['a'], texts: ['ok'], scroll: false, any: true });
    expect(parseReplayEchoSpec({ scale: 0.5 })).toMatchObject({ scale: 0.5 });
  });
});
