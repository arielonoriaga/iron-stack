import { describe, expect, test } from 'bun:test';
import { placeFindings, reviewPayload, validateFindings, validLines, type Finding } from './pr-review';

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
