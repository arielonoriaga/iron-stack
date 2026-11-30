type StorageLike = {
  getItem(key: string): string | null;
  key(index: number): string | null;
  readonly length: number;
};

type StorageEventLike = Event & { key?: string | null; storageArea?: unknown };

type LockQuery = { held?: Array<{ name?: string }>; pending?: Array<{ name?: string }> };

type IsolationScope = Record<string, unknown> & {
  addEventListener?: (type: string, listener: (ev: StorageEventLike) => void, capture: boolean) => void;
  removeEventListener?: (type: string, listener: (ev: StorageEventLike) => void, capture: boolean) => void;
};

export function isolateFollowerStorageChannels(scope: IsolationScope, prefix: string, restoreKey: string): void {
  if (scope[restoreKey]) return;
  const NAME_PROPERTY = 'name';
  const undo: Array<() => void> = [];
  const redefine = (owner: object, key: string, descriptor: PropertyDescriptor) => {
    const original = Object.getOwnPropertyDescriptor(owner, key);
    const installed = descriptor.value;
    undo.push(() => {
      const wrappedSinceByAnotherShim = installed !== undefined && (owner as Record<string, unknown>)[key] !== installed;
      if (wrappedSinceByAnotherShim) return;
      if (original) Object.defineProperty(owner, key, original);
      else delete (owner as Record<string, unknown>)[key];
    });
    Object.defineProperty(owner, key, { configurable: true, ...descriptor });
  };
  const unprefixed = (name: string) => (name.startsWith(prefix) ? name.slice(prefix.length) : name);
  const requireArgs = (args: unknown[], count: number, method: string) => {
    if (args.length < count) throw new TypeError(`Failed to execute '${method}' on 'Storage': ${count} argument(s) required`);
  };

  const NativeChannel = scope.BroadcastChannel as (new (...args: unknown[]) => object) | undefined;
  if (typeof NativeChannel === 'function') {
    const nativeName = Object.getOwnPropertyDescriptor(NativeChannel.prototype, NAME_PROPERTY)?.get;
    class FollowerBroadcastChannel extends NativeChannel {
      constructor(...args: unknown[]) {
        super(...(args.length === 0 ? [] : [prefix + String(args[0])]));
      }
    }
    if (nativeName) {
      Object.defineProperty(FollowerBroadcastChannel.prototype, NAME_PROPERTY, {
        configurable: true,
        get(this: object) {
          return unprefixed(String(nativeName.call(this)));
        },
      });
    }
    redefine(scope, 'BroadcastChannel', { value: FollowerBroadcastChannel, writable: true });
  }

  const NativeLockManager = scope.LockManager as { prototype: Record<string, unknown> } | undefined;
  const nativeRequest = NativeLockManager?.prototype.request as ((...args: unknown[]) => unknown) | undefined;
  const nativeQuery = NativeLockManager?.prototype.query as (() => Promise<LockQuery>) | undefined;
  if (NativeLockManager && typeof nativeRequest === 'function') {
    redefine(NativeLockManager.prototype, 'request', {
      writable: true,
      value: function request(this: unknown, ...args: unknown[]) {
        if (args.length > 0) args[0] = prefix + String(args[0]);
        const callback = args.at(-1);
        if (args.length > 1 && typeof callback === 'function') {
          args[args.length - 1] = (lock: { name?: string } | null) =>
            callback(
              lock &&
                new Proxy(lock, {
                  get: (target, prop) => (prop === NAME_PROPERTY ? unprefixed(String(target.name)) : Reflect.get(target, prop, target)),
                }),
            );
        }
        return nativeRequest.apply(this, args);
      },
    });
  }
  if (NativeLockManager && typeof nativeQuery === 'function') {
    const ownLocks = (locks: Array<{ name?: string }> = []) =>
      locks.filter((l) => String(l.name).startsWith(prefix)).map((l) => ({ ...l, name: unprefixed(String(l.name)) }));
    redefine(NativeLockManager.prototype, 'query', {
      writable: true,
      value: async function query(this: unknown) {
        const snapshot = await nativeQuery.call(this);
        return { held: ownLocks(snapshot.held), pending: ownLocks(snapshot.pending) };
      },
    });
  }

  let shared: StorageLike | null = null;
  try {
    shared = (scope.localStorage as StorageLike | undefined) ?? null;
  } catch {
    shared = null;
  }
  if (shared) {
    const sharedStorage = shared;
    const written = new Map<string, string>();
    const removed = new Set<string>();
    const sharedKeys = (): string[] => {
      const all: string[] = [];
      for (let i = 0; i < sharedStorage.length; i += 1) {
        const key = sharedStorage.key(i);
        if (key !== null) all.push(key);
      }
      return all;
    };
    const read = (key: string): string | null => {
      const own = written.get(key);
      if (own !== undefined) return own;
      return removed.has(key) ? null : sharedStorage.getItem(key);
    };
    const keys = (): string[] => {
      const all = new Set(sharedKeys().filter((key) => !removed.has(key)));
      for (const key of written.keys()) all.add(key);
      return [...all];
    };
    const write = (key: string, value: string) => {
      written.set(key, value);
      removed.delete(key);
    };
    const remove = (key: string) => {
      written.delete(key);
      removed.add(key);
    };
    const api: Record<string, unknown> = {
      getItem: (...args: unknown[]) => {
        requireArgs(args, 1, 'getItem');
        return read(String(args[0]));
      },
      setItem: (...args: unknown[]) => {
        requireArgs(args, 2, 'setItem');
        write(String(args[0]), String(args[1]));
      },
      removeItem: (...args: unknown[]) => {
        requireArgs(args, 1, 'removeItem');
        remove(String(args[0]));
      },
      clear: () => {
        written.clear();
        for (const key of sharedKeys()) removed.add(key);
      },
      key: (...args: unknown[]) => {
        requireArgs(args, 1, 'key');
        return keys()[Number(args[0])] ?? null;
      },
      get length() {
        return keys().length;
      },
    };
    const storagePrototype = Object.getPrototypeOf(sharedStorage) as Record<string, unknown>;
    const overlay = new Proxy(Object.create(storagePrototype) as object, {
      get(target, prop) {
        if (typeof prop === 'symbol') return Reflect.get(target, prop);
        if (Object.hasOwn(api, prop)) return api[prop];
        if (prop in target) return Reflect.get(target, prop);
        return read(prop) ?? undefined;
      },
      set(target, prop, value) {
        if (typeof prop === 'symbol') return Reflect.set(target, prop, value);
        write(prop, String(value));
        return true;
      },
      deleteProperty(target, prop) {
        if (typeof prop === 'symbol') return Reflect.deleteProperty(target, prop);
        remove(prop);
        return true;
      },
      has(target, prop) {
        if (typeof prop === 'symbol') return Reflect.has(target, prop);
        return Object.hasOwn(api, prop) || prop in target || read(prop) !== null;
      },
      ownKeys: () => keys(),
      getOwnPropertyDescriptor(target, prop) {
        if (typeof prop === 'symbol') return Reflect.getOwnPropertyDescriptor(target, prop);
        const value = read(prop);
        return value === null ? undefined : { value, writable: true, enumerable: true, configurable: true };
      },
    });
    for (const method of ['getItem', 'setItem', 'removeItem', 'clear', 'key']) {
      const native = storagePrototype[method];
      if (typeof native !== 'function') continue;
      const routed = function (this: unknown, ...args: unknown[]) {
        return this === overlay ? (api[method] as (...a: unknown[]) => unknown)(...args) : native.apply(this, args);
      };
      Object.defineProperty(routed, NAME_PROPERTY, { value: native.name, configurable: true });
      Object.defineProperty(routed, 'length', { value: native.length, configurable: true });
      redefine(storagePrototype, method, { writable: true, value: routed });
    }
    redefine(scope, 'localStorage', { get: () => overlay });

    const adoptLeaderWrite = (ev: StorageEventLike) => {
      if (ev.storageArea !== undefined && ev.storageArea !== sharedStorage) return;
      if (ev.key === null || ev.key === undefined) {
        written.clear();
        removed.clear();
      } else {
        written.delete(ev.key);
        removed.delete(ev.key);
      }
      ev.stopImmediatePropagation();
    };
    scope.addEventListener?.('storage', adoptLeaderWrite, true);
    undo.push(() => scope.removeEventListener?.('storage', adoptLeaderWrite, true));
  }

  Object.defineProperty(scope, restoreKey, {
    configurable: true,
    writable: true,
    value: () => {
      undo.reverse().forEach((restore) => restore());
      delete scope[restoreKey];
    },
  });
}

const FOLLOWER_STORAGE_RESTORE_KEY = '__ironFollowerStorageRestore';

export function followerStorageIsolationScript(prefix: string): string {
  return `(${isolateFollowerStorageChannels.toString()})(globalThis,${JSON.stringify(prefix)},${JSON.stringify(FOLLOWER_STORAGE_RESTORE_KEY)});`;
}

export const FOLLOWER_STORAGE_RESTORE = `globalThis.${FOLLOWER_STORAGE_RESTORE_KEY}&&globalThis.${FOLLOWER_STORAGE_RESTORE_KEY}();`;
