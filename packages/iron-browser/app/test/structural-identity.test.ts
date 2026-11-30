import { describe, expect, test } from 'bun:test';
import { isVolatileLooking, structuralIdentityOf, structurallyCompatible } from '../src/shared/structural-identity';

const NOW = 1_764_460_800_000;
const URL_BET = 'https://app.example.com/api/bet';
const NO_GESTURE = null;
const GESTURE = 7;

const identity = (postData: string, gestureSeq: number | null = NO_GESTURE, url = URL_BET) => {
  const id = structuralIdentityOf({ scope: 'tab::Fetch::https://app.example.com::h', method: 'POST', url, postData, formEncoded: false, gestureSeq });
  if (!id) throw new Error('no identity');
  return id;
};

describe('structural identity (P4)', () => {
  test('unseen random field names match when both values look random', () => {
    const leader = identity('{"amount":10,"x_nonce":"5f1c2a9e-0b7d-4c3e-9a61-2f8d7b3c4e10"}');
    const follower = identity('{"amount":10,"x_nonce":"a93e77d1-6c2b-4f08-8d15-7e4b0c9f2a31"}');
    expect(structurallyCompatible(leader, follower, NOW)).toBe(true);
  });

  test('timestamps near now are volatile, other numbers are not', () => {
    expect(isVolatileLooking(NOW - 1500, NOW)).toBe(true);
    expect(isVolatileLooking(Math.floor(NOW / 1000), NOW)).toBe(true);
    expect(isVolatileLooking(10, NOW)).toBe(false);
    const leader = identity('{"amount":10,"clientSeqId":' + (NOW - 20) + '}');
    expect(structurallyCompatible(leader, identity('{"amount":10,"clientSeqId":' + NOW + '}'), NOW)).toBe(true);
    expect(structurallyCompatible(identity('{"amount":10}'), identity('{"amount":20}'), NOW)).toBe(false);
  });

  test('low-entropy differences need the same gesture', () => {
    const leader = identity('{"a":1,"deviceType":"desktop"}', GESTURE);
    expect(structurallyCompatible(leader, identity('{"a":1,"deviceType":"mobile"}', GESTURE), NOW)).toBe(true);
    expect(structurallyCompatible(leader, identity('{"a":1,"deviceType":"mobile"}', GESTURE + 1), NOW)).toBe(false);
    expect(structurallyCompatible(identity('{"a":1,"deviceType":"desktop"}'), identity('{"a":1,"deviceType":"mobile"}'), NOW)).toBe(false);
  });

  test('a different shape, path or scope never matches, even in the same gesture', () => {
    const leader = identity('{"a":1,"b":2}', GESTURE);
    expect(structurallyCompatible(leader, identity('{"a":1}', GESTURE), NOW)).toBe(false);
    expect(structurallyCompatible(leader, identity('{"a":1,"b":"2"}', GESTURE), NOW)).toBe(false);
    expect(structurallyCompatible(leader, identity('{"a":1,"b":2}', GESTURE, 'https://app.example.com/api/cashout'), NOW)).toBe(false);
  });

  test('short or dictionary-like strings are not treated as random', () => {
    for (const value of ['mobile', 'aaaaaaaaaaaaaaaaaaaa', 'desktop-landscape-mode', 'abc123']) {
      expect(isVolatileLooking(value, NOW)).toBe(false);
    }
    expect(isVolatileLooking('d41d8cd98f00b204e9800998ecf8427e', NOW)).toBe(true);
  });

  test('different amounts or other numbers never match, even in the same gesture', () => {
    expect(structurallyCompatible(identity('{"amount":5,"kind":"bet"}', GESTURE), identity('{"amount":0,"kind":"ping"}', GESTURE), NOW)).toBe(false);
    expect(structurallyCompatible(identity('{"amount":5}', GESTURE), identity('{"amount":10}', GESTURE), NOW)).toBe(false);
  });

  test('identity-like fields (round, bet, session ids) must be equal even when they look random', () => {
    for (const [a, b] of [
      ['round-8f3a1c2e9b7d4a01', 'round-1b2c3d4e5f6a7b8c'],
      ['bet_20261130_ab12cd34ef', 'bet_20261130_zz99yy88xx'],
    ]) {
      expect(structurallyCompatible(identity('{"roundId":"' + a + '"}'), identity('{"roundId":"' + b + '"}'), NOW)).toBe(false);
      expect(structurallyCompatible(identity('{"betRef":"' + a + '"}', GESTURE), identity('{"betRef":"' + b + '"}', GESTURE), NOW)).toBe(false);
    }
  });

  test('random-looking values that share most characters are not independent nonces', () => {
    expect(structurallyCompatible(identity('{"token":"5f3a9c1e7b2d4a60"}'), identity('{"token":"5f3a9c1e7b2d4a61"}'), NOW)).toBe(false);
  });

  test('bodies above the structural size cap get no identity', () => {
    expect(structuralIdentityOf({ scope: 's', method: 'POST', url: URL_BET, postData: '{"a":"' + 'x'.repeat(70_000) + '"}', formEncoded: false, gestureSeq: NO_GESTURE })).toBeNull();
  });

  test('query values and form fields are leaves too', () => {
    const a = identity('', NO_GESTURE, URL_BET + '?rnd=Zq81LmN0pXv4Tb7Ke2Wd');
    const b = identity('', NO_GESTURE, URL_BET + '?rnd=Hy3Qe9Rs6Uw1Ia5Ok8Fj');
    expect(structurallyCompatible(a, b, NOW)).toBe(true);
    const form = (body: string) => structuralIdentityOf({ scope: 's', method: 'POST', url: URL_BET, postData: body, formEncoded: true, gestureSeq: NO_GESTURE })!;
    expect(structurallyCompatible(form('amount=5&token=Zq81LmN0pXv4Tb7Ke2Wd'), form('amount=5&token=Hy3Qe9Rs6Uw1Ia5Ok8Fj'), NOW)).toBe(true);
    expect(structurallyCompatible(form('amount=5'), form('amount=6'), NOW)).toBe(false);
  });
});
