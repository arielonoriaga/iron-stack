import { describe, expect, test } from 'bun:test';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { StructuredLogger } from '../src/main/diagnostics';

function withLogger(run: (logger: StructuredLogger, dir: string) => Promise<void> | void) {
  return async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'iron-log-buffer-'));
    try {
      await run(new StructuredLogger(path.join(dir, 'logs')), dir);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  };
}

function events(logPath: string): string[] {
  return fs
    .readFileSync(logPath, 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((line) => (JSON.parse(line) as { event: string }).event);
}

async function waitForEvents(logPath: string, count: number): Promise<string[]> {
  const deadline = Date.now() + 2_000;
  while (events(logPath).length < count && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  return events(logPath);
}

describe('StructuredLogger write paths', () => {
  test(
    'info and warn lines are appended after the calling turn of the event loop',
    withLogger(async (logger) => {
      logger.info('rpc.begin', { id: 1 });
      logger.warn('viewport.unresponsive', { id: 1 });
      expect(events(logger.logPath)).toEqual([]);
      expect(await waitForEvents(logger.logPath, 2)).toEqual(['rpc.begin', 'viewport.unresponsive']);
    }),
  );

  test(
    'error and fatal lines are on disk when the call returns, after the lines buffered before them',
    withLogger((logger) => {
      logger.info('rpc.begin', { id: 7 });
      logger.fatal('process.uncaught_exception', { error: new Error('boom') });
      expect(events(logger.logPath)).toEqual(['rpc.begin', 'process.uncaught_exception']);
      logger.info('rpc.begin', { id: 8 });
      logger.error('rpc.end', { id: 8, ok: false });
      expect(events(logger.logPath)).toEqual(['rpc.begin', 'process.uncaught_exception', 'rpc.begin', 'rpc.end']);
    }),
  );

  test(
    'tailLines includes lines still waiting to be appended',
    withLogger((logger) => {
      logger.info('rpc.end', { id: 3, ok: true });
      expect(logger.tailLines(5).map((line) => (JSON.parse(line) as { event: string }).event)).toEqual(['rpc.end']);
    }),
  );

  test(
    'buffered lines never follow a log path swapped for a symlink',
    withLogger(async (logger, dir) => {
      const decoy = path.join(dir, 'decoy.txt');
      fs.writeFileSync(decoy, '');
      fs.rmSync(logger.logPath);
      fs.symlinkSync(decoy, logger.logPath);
      logger.info('rpc.begin', { id: 9 });
      logger.info('rpc.end', { id: 9 });
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(fs.readFileSync(decoy, 'utf8')).toBe('');
    }),
  );

  test(
    'logging never throws once the log directory becomes unusable',
    withLogger(async (logger) => {
      fs.rmSync(logger.logDir, { recursive: true, force: true });
      fs.writeFileSync(logger.logDir, 'not a directory');
      expect(() => logger.info('rpc.begin', { id: 1 })).not.toThrow();
      expect(() => logger.fatal('process.uncaught_exception', { id: 1 })).not.toThrow();
      expect(() => logger.flushSync()).not.toThrow();
      await new Promise((resolve) => setTimeout(resolve, 20));
    }),
  );
});

describe('StructuredLogger lines that must survive a blocked main thread', () => {
  test(
    'infoBeforeBlockingWork is on disk when the call returns, after the lines buffered before it',
    withLogger((logger) => {
      logger.info('rpc.end', { id: 1, ok: true });
      logger.infoBeforeBlockingWork('rpc.begin', { id: 2 });
      expect(events(logger.logPath)).toEqual(['rpc.end', 'rpc.begin']);
    }),
  );
});
