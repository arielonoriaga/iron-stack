import { expect, test } from 'bun:test';
import { FOLLOWER_SHARED_STATE_ISOLATION, FOLLOWER_SHARED_STATE_RESTORE } from '../src/main/request-dedup';

function fakeBrowserGlobals() {
  const opened: string[] = [];
  class FakeDatabase {
    constructor(readonly rawName: string) {}
  }
  Object.defineProperty(FakeDatabase.prototype, 'name', {
    get(this: FakeDatabase) {
      return this.rawName;
    },
    configurable: true,
  });
  class FakeFactory {}
  const proto = FakeFactory.prototype as unknown as Record<string, unknown>;
  proto.open = (...args: unknown[]) => {
    if (args.length === 0) throw new TypeError('open requires a name');
    opened.push(args.join('@'));
    return new FakeDatabase(String(args[0]));
  };
  proto.deleteDatabase = (name: string) => opened.push('delete ' + name);
  proto.databases = async () => [{ name: '__iron_follower__:outbox', version: 1 }, { name: 'leader-only', version: 1 }];
  class FakeServiceWorker {
    posted = 0;
    postMessage(): void {
      this.posted += 1;
    }
  }
  return { opened, FakeDatabase, FakeFactory, FakeServiceWorker };
}

test('the follower writes IndexedDB into its own namespace and cannot message the service worker', async () => {
  const g = fakeBrowserGlobals();
  const scope = { IDBFactory: g.FakeFactory, IDBDatabase: g.FakeDatabase, ServiceWorker: g.FakeServiceWorker } as Record<string, unknown>;
  const run = (source: string) => new Function('globalThis', 'IDBFactory', 'IDBDatabase', 'ServiceWorker', source)(scope, scope.IDBFactory, scope.IDBDatabase, scope.ServiceWorker);
  run(FOLLOWER_SHARED_STATE_ISOLATION);
  run(FOLLOWER_SHARED_STATE_ISOLATION);
  const factory = new g.FakeFactory() as unknown as { open(n: string): { name: string }; deleteDatabase(n: string): void; databases(): Promise<Array<{ name: string }>> };
  const db = factory.open('outbox');
  (factory as unknown as { open(n: string, v: number): unknown }).open('versioned', 3);
  factory.deleteDatabase('old');
  expect(g.opened).toEqual(['__iron_follower__:outbox', '__iron_follower__:versioned@3', 'delete __iron_follower__:old']);
  expect(() => (factory as unknown as { open(): unknown }).open()).toThrow(TypeError);
  expect(db.name).toBe('outbox');
  expect((await factory.databases()).map((d) => d.name)).toEqual(['outbox']);
  const worker = new g.FakeServiceWorker();
  worker.postMessage();
  expect(worker.posted).toBe(0);

  run(FOLLOWER_SHARED_STATE_RESTORE);
  expect(factory.open('outbox').name).toBe('outbox');
  expect(g.opened.at(-1)).toBe('outbox');
  worker.postMessage();
  expect(worker.posted).toBe(1);
});
