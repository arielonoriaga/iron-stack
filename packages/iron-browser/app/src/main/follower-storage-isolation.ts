type StorageLike = {
  getItem(key: string): string | null;
  key(index: number): string | null;
  readonly length: number;
};

type StorageEventLike = Event & { key?: string | null; storageArea?: unknown };

type IsolationScope = Record<string, unknown> & {
  addEventListener?: (type: string, listener: (ev: StorageEventLike) => void, capture: boolean) => void;
  removeEventListener?: (type: string, listener: (ev: StorageEventLike) => void, capture: boolean) => void;
};

export function isolateFollowerStorageChannels(scope: IsolationScope, prefix: string, restoreKey: string): void {
  if (scope[restoreKey]) return;
  const undo: Array<() => void> = [];
  const keepAndDefine = (key: string, descriptor: PropertyDescriptor) => {
    const original = Object.getOwnPropertyDescriptor(scope, key);
    undo.push(() => {
      if (original) Object.defineProperty(scope, key, original);
      else delete scope[key];
    });
    Object.defineProperty(scope, key, { configurable: true, ...descriptor });
  };

  const NativeChannel = scope.BroadcastChannel as (new (name: string) => object) | undefined;
  if (typeof NativeChannel === 'function') {
    const nativeName = Object.getOwnPropertyDescriptor(NativeChannel.prototype, 'name')?.get;
    class FollowerBroadcastChannel extends NativeChannel {
      constructor(name: string) {
        super(prefix + String(name));
      }
    }
    if (nativeName) {
      Object.defineProperty(FollowerBroadcastChannel.prototype, 'name', {
        configurable: true,
        get(this: object) {
          const name = String(nativeName.call(this));
          return name.startsWith(prefix) ? name.slice(prefix.length) : name;
        },
      });
    }
    keepAndDefine('BroadcastChannel', { value: FollowerBroadcastChannel, writable: true });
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
    let clearedLocally = false;
    const read = (key: string): string | null => {
      const own = written.get(key);
      if (own !== undefined) return own;
      if (clearedLocally || removed.has(key)) return null;
      return sharedStorage.getItem(key);
    };
    const keys = (): string[] => {
      const all = new Set<string>();
      if (!clearedLocally) {
        for (let i = 0; i < sharedStorage.length; i += 1) {
          const key = sharedStorage.key(i);
          if (key !== null && !removed.has(key)) all.add(key);
        }
      }
      for (const key of written.keys()) all.add(key);
      return [...all];
    };
    const api: Record<string, unknown> = {
      getItem: (key: unknown) => read(String(key)),
      setItem: (key: unknown, value: unknown) => {
        written.set(String(key), String(value));
        removed.delete(String(key));
      },
      removeItem: (key: unknown) => {
        written.delete(String(key));
        removed.add(String(key));
      },
      clear: () => {
        written.clear();
        removed.clear();
        clearedLocally = true;
      },
      key: (index: unknown) => keys()[Number(index)] ?? null,
      get length() {
        return keys().length;
      },
    };
    const overlay = new Proxy(Object.create(Object.getPrototypeOf(sharedStorage)) as object, {
      get(target, prop) {
        if (typeof prop === 'symbol') return Reflect.get(target, prop);
        if (prop in api) return api[prop];
        return read(prop) ?? undefined;
      },
      set(target, prop, value) {
        if (typeof prop === 'symbol') return Reflect.set(target, prop, value);
        written.set(prop, String(value));
        removed.delete(prop);
        return true;
      },
      deleteProperty(target, prop) {
        if (typeof prop === 'symbol') return Reflect.deleteProperty(target, prop);
        written.delete(prop);
        removed.add(prop);
        return true;
      },
      has(target, prop) {
        if (typeof prop === 'symbol') return Reflect.has(target, prop);
        return prop in api || read(prop) !== null;
      },
      ownKeys: () => keys(),
      getOwnPropertyDescriptor(target, prop) {
        if (typeof prop === 'symbol') return Reflect.getOwnPropertyDescriptor(target, prop);
        const value = read(prop);
        return value === null ? undefined : { value, writable: true, enumerable: true, configurable: true };
      },
    });
    keepAndDefine('localStorage', { get: () => overlay });

    const adoptLeaderWrite = (ev: StorageEventLike) => {
      if (ev.storageArea !== undefined && ev.storageArea !== sharedStorage) return;
      if (ev.key === null || ev.key === undefined) {
        written.clear();
        removed.clear();
        clearedLocally = false;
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
