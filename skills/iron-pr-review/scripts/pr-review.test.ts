import { describe, expect, test } from 'bun:test';
import { findingMarkers, placeFindings, reviewPayload, runTool, validateFindings, validLines, type Finding, type ScanEnv } from './pr-review';

const diff = [
  'diff --git a/src/a.ts b/src/a.ts',
  '--- a/src/a.ts',
  '+++ b/src/a.ts',
  '@@ -10,4 +10,5 @@ export function a() {',
  ' keep',
  '-gone',
  '+added one',
  '+added two',
  ' keep two',
  '\\ No newline at end of file',
  'diff --git a/old.ts b/old.ts',
  '--- a/old.ts',
  '+++ /dev/null',
  '@@ -1,1 +0,0 @@',
  '-removed',
].join('\n');

const finding = (over: Partial<Finding>): Finding => ({
  id: 'f1', file: 'src/a.ts', line: 11, severity: 'major', category: 'correctness', class: 'Lock, then read',
  title: 'Stale read', body: 'Reads before the lock.', evidence: 'read', ...over,
});

describe('validLines', () => {
  test('counts context and added lines on the new side, skips removed lines and deleted files', () => {
    expect(validLines(diff)).toEqual({ 'src/a.ts': [10, 11, 12, 13] });
  });
});

describe('validateFindings', () => {
  test('rejects unknown severities, bad lines and duplicate ids', () => {
    expect(() => validateFindings([finding({ severity: 'high' as never })])).toThrow('severity');
    expect(() => validateFindings([finding({ line: 0 })])).toThrow('line');
    expect(() => validateFindings([finding({}), finding({})])).toThrow('duplicate');
    expect(validateFindings([finding({})])).toHaveLength(1);
  });
});

describe('placeFindings', () => {
  test('merges findings on one line, worst first, and moves lines outside the diff to the summary', () => {
    const lines = validLines(diff);
    const { inline, outside } = placeFindings([
      finding({ id: 'nit', severity: 'nit' }),
      finding({ id: 'crit', severity: 'critical' }),
      finding({ id: 'far', line: 99 }),
    ], lines);
    expect(inline.map((g) => g.map((f) => f.id))).toEqual([['crit', 'nit']]);
    expect(outside.map((f) => f.id)).toEqual(['far']);
  });
});

describe('findingMarkers', () => {
  test('reads every finding of a merged comment, so a reply can be tied to each of them', () => {
    const p = reviewPayload([finding({ id: 'a', class: 'Lock, then read' }), finding({ id: 'b', severity: 'nit', class: 'new: x y' })], validLines(diff), 'abc', 'S.');
    expect(findingMarkers(p.comments[0].body)).toEqual([{ id: 'a', class: 'Lock, then read' }, { id: 'b', class: 'new: x y' }]);
  });
});

describe('runTool', () => {
  const env = { ctx: { baseRefOid: 'b', headRefOid: 'h', validLines: {} }, outDir: '/tmp', add: () => {} } as ScanEnv;
  const spec = (run: () => Promise<string | void>) => ({ name: 'probe', bin: 'sh', skipReason: 'no files', targets: (f: string[]) => f, run });

  test('a scanner that crashes is recorded as failed, never as clean', async () => {
    expect(await runTool(spec(async () => { throw new Error('exited 2'); }), env, ['a.ts'])).toBe('failed: exited 2');
  });

  test('no matching files is a skip with its reason, and a missing binary is unavailable', async () => {
    expect(await runTool(spec(async () => {}), env, [])).toBe('skipped: no files');
    expect(await runTool({ ...spec(async () => {}), bin: 'no-such-scanner-xyz' }, env, ['a.ts'])).toBe('unavailable');
    expect(await runTool(spec(async () => {}), env, ['a.ts'])).toBe('ok');
  });
});

describe('reviewPayload', () => {
  test('pins the head sha, posts a COMMENT review and tags each finding for harvest', () => {
    const p = reviewPayload([finding({ suggestion: 'fixed()' }), finding({ id: 'far', line: 99, severity: 'minor' })], validLines(diff), 'abc123', 'Summary.');
    expect(p.commit_id).toBe('abc123');
    expect(p.event).toBe('COMMENT');
    expect(p.comments).toEqual([expect.objectContaining({ path: 'src/a.ts', line: 11, side: 'RIGHT' })]);
    expect(p.comments[0].body).toContain('iron-pr-review:f1 class=Lock,_then_read');
    expect(p.comments[0].body).toContain('suggestion');
    expect(p.body).toContain('1 Major, 1 Minor');
    expect(p.body).toContain('src/a.ts:99');
  });
});
