import { describe, expect, test } from 'bun:test';
import {
  FOLLOWER_STORAGE_RESTORE,
  followerStorageIsolationScript,
  isolateFollowerStorageChannels,
} from '../src/main/follower-storage-isolation';

const PREFIX = '__iron_follower__:';
const RESTORE_KEY = '__ironFollowerStorageRestore';

class FakeStorage {
  readonly items = new Map<string, string>();
  getItem(key: string): string | null {
    return this.items.get(key) ?? null;
  }
  setItem(key: string, value: string): void {
    this.items.set(key, value);
  }
  key(index: number): string | null {
    return [...this.items.keys()][index] ?? null;
  }
  get length(): number {
    return this.items.size;
  }
}

function fakeScope() {
  const opened: Array<string | undefined> = [];
  class FakeChannel {
    readonly #name: string | undefined;
    constructor(name?: string) {
      this.#name = name;
      opened.push(name);
    }
    get name(): string | undefined {
      return this.#name;
    }
  }
  const shared = new FakeStorage();
  const lockRequests: string[] = [];
  class FakeLockManager {
    request(name: string, ...rest: unknown[]): Promise<unknown> {
      lockRequests.push(name);
      const callback = rest.at(-1);
      return Promise.resolve(typeof callback === 'function' ? callback({ name, mode: 'exclusive' }) : name);
    }
    async query() {
      return { held: [{ name: PREFIX + 'leader-election' }, { name: 'leader-election' }], pending: [{ name: 'other' }] };
    }
  }
  const listeners = new Map<string, Array<(ev: any) => void>>();
  const scope: Record<string, any> = {
    BroadcastChannel: FakeChannel,
    LockManager: FakeLockManager,
    localStorage: shared,
    addEventListener: (type: string, fn: (ev: any) => void) => listeners.set(type, [...(listeners.get(type) ?? []), fn]),
    removeEventListener: (type: string, fn: (ev: any) => void) =>
      listeners.set(type, (listeners.get(type) ?? []).filter((l) => l !== fn)),
  };
  const dispatchStorage = (key: string | null) => {
    let stopped = false;
    const ev = { key, storageArea: shared, stopImmediatePropagation: () => (stopped = true) };
    for (const fn of listeners.get('storage') ?? []) fn(ev);
    return stopped;
  };
  return { scope, shared, opened, FakeChannel, FakeLockManager, lockRequests, listeners, dispatchStorage };
}

function isolatedScope() {
  const env = fakeScope();
  isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
  return env;
}

describe('follower storage and channel isolation', () => {
  test('follower broadcast channels live in their own namespace but keep their name', () => {
    const env = isolatedScope();
    const channel = new env.scope.BroadcastChannel('guard');
    expect(env.opened).toEqual([PREFIX + 'guard']);
    expect(channel.name).toBe('guard');
    expect(channel).toBeInstanceOf(env.FakeChannel);
  });

  test('follower localStorage reads the shared store but keeps its writes private', () => {
    const env = fakeScope();
    env.shared.setItem('token', 'leader');
    env.shared.setItem('theme', 'dark');
    isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
    const ls = env.scope.localStorage;
    expect(ls.getItem('token')).toBe('leader');
    ls.setItem('tab-lock', 'follower');
    ls.token = 'follower-token';
    expect(env.shared.items).toEqual(new Map([['token', 'leader'], ['theme', 'dark']]));
    expect(ls.getItem('tab-lock')).toBe('follower');
    expect(ls.token).toBe('follower-token');
    ls.removeItem('theme');
    expect(ls.getItem('theme')).toBeNull();
    expect('theme' in ls).toBe(false);
    expect(Object.keys(ls).sort()).toEqual(['tab-lock', 'token']);
    expect(ls.length).toBe(2);
    ls.clear();
    expect(ls.length).toBe(0);
    expect(ls.getItem('token')).toBeNull();
    expect(env.shared.items.size).toBe(2);
  });

  test('a leader write reaches follower reads, and its storage event never reaches the page', () => {
    const env = isolatedScope();
    const ls = env.scope.localStorage;
    ls.setItem('token', 'follower');
    env.shared.setItem('token', 'leader-refreshed');
    expect(env.dispatchStorage('token')).toBe(true);
    expect(ls.getItem('token')).toBe('leader-refreshed');
    ls.clear();
    env.shared.setItem('after-clear', 'x');
    expect(env.dispatchStorage(null)).toBe(true);
    expect(ls.getItem('after-clear')).toBe('x');
  });

  test('after a follower clear, a later leader write is visible again', () => {
    const env = fakeScope();
    env.shared.setItem('token', 'old');
    isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
    const ls = env.scope.localStorage;
    ls.clear();
    expect(ls.getItem('token')).toBeNull();
    env.shared.setItem('fresh', 'leader');
    expect(ls.getItem('fresh')).toBe('leader');
    env.shared.setItem('token', 'new');
    env.dispatchStorage('token');
    expect(ls.getItem('token')).toBe('new');
  });

  test('the overlay behaves like a Storage for native method calls, prototype lookups and argument checks', () => {
    const env = fakeScope();
    env.shared.setItem('k', 'shared');
    isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
    const ls = env.scope.localStorage;
    FakeStorage.prototype.setItem.call(ls, 'k', 'mine');
    expect(FakeStorage.prototype.getItem.call(ls, 'k')).toBe('mine');
    expect(env.shared.getItem('k')).toBe('shared');
    expect(ls.constructor).toBe(FakeStorage);
    expect(FakeStorage.prototype.setItem.name).toBe('setItem');
    expect(FakeStorage.prototype.setItem.length).toBe(2);
    expect('constructor' in ls).toBe(true);
    expect(() => ls.setItem('only-key')).toThrow(TypeError);
    expect(() => ls.getItem()).toThrow(TypeError);
  });

  test('follower web locks live in their own namespace and only its own locks are reported', async () => {
    const env = isolatedScope();
    const locks = new env.FakeLockManager();
    await locks.request('leader-election');
    expect(env.lockRequests).toEqual([PREFIX + 'leader-election']);
    expect(await locks.query()).toEqual({ held: [{ name: 'leader-election' }], pending: [] });
    const granted = await locks.request('leader-election', { ifAvailable: true }, (lock: { name: string; mode: string }) => [lock.name, lock.mode]);
    expect(granted).toEqual(['leader-election', 'exclusive']);
    expect(env.lockRequests.at(-1)).toBe(PREFIX + 'leader-election');
    env.scope[RESTORE_KEY]();
    await locks.request('leader-election');
    expect(env.lockRequests.at(-1)).toBe('leader-election');
  });

  test('a channel opened without a name is passed through so the native constructor can reject it', () => {
    const env = isolatedScope();
    new env.scope.BroadcastChannel();
    expect(env.opened).toEqual([undefined]);
  });

  test('restore keeps a Storage wrapper another shim installed on top of the follower routing', () => {
    const env = isolatedScope();
    const routed = FakeStorage.prototype.getItem;
    const relayWrapper = function relayGetItem(this: FakeStorage, key: string) {
      return routed.call(this, key);
    };
    FakeStorage.prototype.getItem = relayWrapper;
    env.scope[RESTORE_KEY]();
    expect(FakeStorage.prototype.getItem).toBe(relayWrapper);
    env.shared.setItem('k', 'v');
    expect(env.shared.getItem('k')).toBe('v');
  });

  test('restore puts the native channel and storage back and stops intercepting events', () => {
    const env = isolatedScope();
    isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
    expect(env.listeners.get('storage')?.length).toBe(1);
    env.scope[RESTORE_KEY]();
    expect(env.scope.BroadcastChannel).toBe(env.FakeChannel);
    expect(env.scope.localStorage).toBe(env.shared);
    expect(env.dispatchStorage('token')).toBe(false);
    expect(env.scope[RESTORE_KEY]).toBeUndefined();
  });

  test('the injected script string installs and restores the same isolation', () => {
    const env = fakeScope();
    new Function('globalThis', followerStorageIsolationScript(PREFIX))(env.scope);
    new env.scope.BroadcastChannel('guard');
    env.scope.localStorage.setItem('k', 'v');
    expect(env.opened).toEqual([PREFIX + 'guard']);
    expect(env.shared.items.size).toBe(0);
    new Function('globalThis', FOLLOWER_STORAGE_RESTORE)(env.scope);
    expect(env.scope.localStorage).toBe(env.shared);
  });

  test('an origin whose localStorage throws still gets the channel namespace', () => {
    const env = fakeScope();
    Object.defineProperty(env.scope, 'localStorage', {
      configurable: true,
      get() {
        throw new Error('SecurityError');
      },
    });
    isolateFollowerStorageChannels(env.scope, PREFIX, RESTORE_KEY);
    new env.scope.BroadcastChannel('guard');
    expect(env.opened).toEqual([PREFIX + 'guard']);
  });
});
