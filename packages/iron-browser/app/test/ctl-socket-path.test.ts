import { describe, expect, test } from 'bun:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  assertControlSocketPathFits,
  ControlSocketServer,
  MAX_UNIX_SOCKET_PATH_BYTES,
} from '../src/main/ctl-socket';

describe('control socket path length', () => {
  test('a path within the Unix socket limit passes unchanged', () => {
    const fits = '/' + 'a'.repeat(MAX_UNIX_SOCKET_PATH_BYTES - 1);
    expect(() => assertControlSocketPathFits(fits)).not.toThrow();
  });

  test('a path one byte over the limit names the limit, its byte length and the path', () => {
    const tooLong = '/' + 'a'.repeat(MAX_UNIX_SOCKET_PATH_BYTES);
    expect(() => assertControlSocketPathFits(tooLong)).toThrow(
      `control socket path is ${MAX_UNIX_SOCKET_PATH_BYTES + 1} bytes, over the ${MAX_UNIX_SOCKET_PATH_BYTES}-byte Unix socket path limit: ${tooLong}`,
    );
  });

  test('length is counted in UTF-8 bytes, not characters', () => {
    const multibyte = '/' + 'é'.repeat(Math.ceil(MAX_UNIX_SOCKET_PATH_BYTES / 2));
    expect(multibyte.length).toBeLessThanOrEqual(MAX_UNIX_SOCKET_PATH_BYTES);
    expect(() => assertControlSocketPathFits(multibyte)).toThrow('Unix socket path limit');
  });

  test('start() rejects an over-long path before creating its directory', async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'ib-sock-'));
    try {
      const dir = path.join(root, 'd'.repeat(MAX_UNIX_SOCKET_PATH_BYTES));
      const server = new ControlSocketServer({} as never, path.join(dir, 'ctl.sock'));
      await expect(server.start()).rejects.toThrow('Unix socket path limit');
      expect(fs.existsSync(dir)).toBe(false);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
