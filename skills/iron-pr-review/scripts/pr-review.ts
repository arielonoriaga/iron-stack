#!/usr/bin/env bun
import { mkdirSync, readFileSync, writeFileSync, existsSync } from 'node:fs';
import { join } from 'node:path';

export type Severity = 'critical' | 'major' | 'minor' | 'nit';
export const SEVERITIES: Severity[] = ['critical', 'major', 'minor', 'nit'];
const SEVERITY_LABEL: Record<Severity, string> = { critical: 'Critical', major: 'Major', minor: 'Minor', nit: 'Nit' };
const MARKER = 'iron-pr-review';
const MAX_INLINE = 30;
const TICK = '\x60';
const FENCE = TICK.repeat(3);

export interface Finding {
  id: string;
  file: string;
  line: number;
  severity: Severity;
  category: string;
  class: string;
  title: string;
  body: string;
  evidence: 'reproduced' | 'observed' | 'read' | 'inferred';
  fix?: string;
  suggestion?: string;
}

export type ValidLines = Record<string, number[]>;

export function validLines(diff: string): ValidLines {
  const out: ValidLines = {};
  let file: string | null = null;
  let line = 0;
  for (const raw of diff.split('\n')) {
    if (raw.startsWith('+++ ')) {
      file = raw === '+++ /dev/null' ? null : raw.slice(4).replace(/^b\//, '');
      if (file) out[file] ??= [];
      continue;
    }
    const hunk = /^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(raw);
    if (hunk) { line = Number(hunk[1]); continue; }
    if (!file || line === 0 || raw.startsWith('--- ') || raw.startsWith('\\')) continue;
    if (raw.startsWith('-')) continue;
    if (raw.startsWith('+') || raw.startsWith(' ')) { out[file].push(line); line++; }
  }
  return out;
}

export function validateFindings(input: unknown): Finding[] {
  if (!Array.isArray(input)) throw new Error('findings must be a JSON array');
  const ids = new Set<string>();
  return input.map((f, i) => {
    const at = 'finding[' + i + ']';
    for (const k of ['id', 'file', 'category', 'class', 'title', 'body', 'evidence']) {
      if (typeof f?.[k] !== 'string' || !f[k].trim()) throw new Error(at + ': missing ' + k);
    }
    if (!Number.isInteger(f.line) || f.line < 1) throw new Error(at + ': line must be a positive integer');
    if (!SEVERITIES.includes(f.severity)) throw new Error(at + ': severity must be one of ' + SEVERITIES.join('|'));
    if (!['reproduced', 'observed', 'read', 'inferred'].includes(f.evidence)) throw new Error(at + ': bad evidence');
    if (ids.has(f.id)) throw new Error(at + ': duplicate id ' + f.id);
    ids.add(f.id);
    return f as Finding;
  });
}

const rank = (s: Severity) => SEVERITIES.indexOf(s);

export function placeFindings(findings: Finding[], lines: ValidLines) {
  const byAnchor = new Map<string, Finding[]>();
  const outside: Finding[] = [];
  for (const f of [...findings].sort((a, b) => rank(a.severity) - rank(b.severity))) {
    if (!lines[f.file]?.includes(f.line)) { outside.push(f); continue; }
    const key = f.file + ':' + f.line;
    byAnchor.set(key, [...(byAnchor.get(key) ?? []), f]);
  }
  const anchors = [...byAnchor.values()];
  return { inline: anchors.slice(0, MAX_INLINE), outside: [...outside, ...anchors.slice(MAX_INLINE).flat()] };
}

function findingText(f: Finding): string {
  const parts = ['**' + SEVERITY_LABEL[f.severity] + '** · ' + f.category + ' · ' + f.class + ' · evidence: ' + f.evidence, '', '**' + f.title + '**', '', f.body];
  if (f.fix) parts.push('', '**Fix:** ' + f.fix);
  if (f.suggestion !== undefined) parts.push('', FENCE + 'suggestion', f.suggestion, FENCE);
  parts.push('', '<!-- ' + MARKER + ':' + f.id + ' class=' + f.class.replace(/\s+/g, '_') + ' -->');
  return parts.join('\n');
}

export function reviewPayload(findings: Finding[], lines: ValidLines, headSha: string, summary: string) {
  const { inline, outside } = placeFindings(findings, lines);
  const counts = SEVERITIES.map((s) => [s, findings.filter((f) => f.severity === s).length] as const).filter(([, n]) => n > 0);
  const body = [
    summary.trim(),
    '',
    '**Findings:** ' + (counts.length ? counts.map(([s, n]) => n + ' ' + SEVERITY_LABEL[s]).join(', ') : 'none') + ' · ' + inline.length + ' inline',
    ...(outside.length ? ['', '<details><summary>Outside the diff (' + outside.length + ')</summary>', '', ...outside.map((f) => '- ' + TICK + f.file + ':' + f.line + TICK + ' ' + SEVERITY_LABEL[f.severity] + ': ' + f.title + ' <!-- ' + MARKER + ':' + f.id + ' -->'), '', '</details>'] : []),
    '',
    '<sub>Reply to a comment with why it is wrong or a team preference; ' + TICK + 'pr-review.ts harvest' + TICK + ' turns replies into review learnings.</sub>',
    '<!-- ' + MARKER + ':summary -->',
  ].join('\n');
  return {
    commit_id: headSha,
    event: 'COMMENT',
    body,
    comments: inline.map((group) => ({ path: group[0].file, line: group[0].line, side: 'RIGHT', body: group.map(findingText).join('\n\n---\n\n') })),
  };
}

async function sh(cmd: string[], opts: { cwd?: string; allowFail?: boolean; timeoutMs?: number } = {}) {
  const p = Bun.spawn(cmd, { cwd: opts.cwd, stdout: 'pipe', stderr: 'pipe' });
  const timer = setTimeout(() => p.kill(), opts.timeoutMs ?? 300_000);
  const [stdout, stderr, code] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text(), p.exited]);
  clearTimeout(timer);
  if (code !== 0 && !opts.allowFail) throw new Error(cmd.join(' ') + ' exited ' + code + ': ' + stderr.slice(0, 500));
  return { stdout, stderr, code };
}

const available = async (bin: string) => (await sh(['sh', '-c', 'command -v ' + bin], { allowFail: true })).code === 0;

async function prContext(pr: string, outDir: string) {
  const meta = JSON.parse((await sh(['gh', 'pr', 'view', pr, '--json', 'number,title,url,headRefOid,baseRefOid,baseRefName,headRefName,state,files'])).stdout);
  const nwo = JSON.parse((await sh(['gh', 'repo', 'view', '--json', 'nameWithOwner'])).stdout).nameWithOwner;
  const diff = (await sh(['gh', 'pr', 'diff', pr])).stdout;
  const lines = validLines(diff);
  mkdirSync(outDir, { recursive: true });
  writeFileSync(join(outDir, 'diff.patch'), diff);
  const context = { nwo, ...meta, files: meta.files.map((f: { path: string }) => f.path), validLines: lines };
  writeFileSync(join(outDir, 'context.json'), JSON.stringify(context, null, 2));
  return context;
}

interface ToolFinding { tool: string; file: string; line: number; rule: string; message: string; severity: string; inDiff: boolean }

async function scan(pr: string, outDir: string) {
  const ctx = JSON.parse(readFileSync(join(outDir, 'context.json'), 'utf8'));
  const head = (await sh(['git', 'rev-parse', 'HEAD'])).stdout.trim();
  if (head !== ctx.headRefOid) throw new Error('checkout is at ' + head + ', PR head is ' + ctx.headRefOid + ': scan the pinned state');
  const files: string[] = ctx.files.filter((f: string) => existsSync(f));
  const inDiff = (file: string, line: number) => Boolean(ctx.validLines[file]?.includes(line));
  const found: ToolFinding[] = [];
  const ran: Record<string, string> = {};
  const add = (tool: string, file: string, line: number, rule: string, message: string, severity: string) =>
    found.push({ tool, file, line, rule, message: message.slice(0, 400), severity, inDiff: inDiff(file, line) });

  const code = files.filter((f) => /\.(ts|tsx|js|jsx|py|go|rs|rb|java|php|sh)$/.test(f));
  if (!code.length) ran.semgrep = 'skipped: no source files';
  else if (!(await available('semgrep'))) ran.semgrep = 'unavailable';
  else {
    const r = await sh(['semgrep', 'scan', '--config', 'p/default', '--metrics', 'off', '--json', '--quiet', ...code], { allowFail: true, timeoutMs: 600_000 });
    try {
      for (const x of JSON.parse(r.stdout).results ?? []) add('semgrep', x.path, x.start.line, x.check_id, x.extra.message, x.extra.severity);
      ran.semgrep = 'ok';
    } catch { ran.semgrep = 'failed: ' + r.stderr.slice(0, 200); }
  }

  if (!(await available('gitleaks'))) ran.gitleaks = 'unavailable';
  else {
    const report = join(outDir, 'gitleaks.json');
    const r = await sh(['gitleaks', 'git', '--no-banner', '--log-opts', ctx.baseRefOid + '..' + ctx.headRefOid, '--report-format', 'json', '--report-path', report], { allowFail: true });
    if (existsSync(report)) {
      for (const x of JSON.parse(readFileSync(report, 'utf8')) ?? []) add('gitleaks', x.File, x.StartLine, x.RuleID, x.Description, 'ERROR');
      ran.gitleaks = 'ok';
    } else ran.gitleaks = 'failed: ' + r.stderr.slice(0, 200);
  }

  const lockfiles = files.filter((f) => /(^|\/)(bun\.lock|package-lock\.json|pnpm-lock\.yaml|yarn\.lock|Cargo\.lock|uv\.lock|poetry\.lock|go\.sum|Gemfile\.lock)$/.test(f));
  if (!lockfiles.length) ran['osv-scanner'] = 'skipped: no lockfile changed';
  else if (!(await available('osv-scanner'))) ran['osv-scanner'] = 'unavailable';
  else {
    const r = await sh(['osv-scanner', 'scan', 'source', '--format', 'json', ...lockfiles.flatMap((l) => ['-L', l])], { allowFail: true });
    try {
      for (const res of JSON.parse(r.stdout).results ?? []) for (const p of res.packages ?? []) for (const v of p.vulnerabilities ?? [])
        add('osv-scanner', res.source.path, 1, v.id, p.package.name + '@' + p.package.version + ': ' + (v.summary ?? ''), 'WARNING');
      ran['osv-scanner'] = 'ok';
    } catch { ran['osv-scanner'] = 'failed: ' + r.stderr.slice(0, 200); }
  }

  const shells = files.filter((f) => f.endsWith('.sh'));
  if (!shells.length) ran.shellcheck = 'skipped: no shell files';
  else if (!(await available('shellcheck'))) ran.shellcheck = 'unavailable';
  else {
    const r = await sh(['shellcheck', '-f', 'json', ...shells], { allowFail: true });
    for (const x of JSON.parse(r.stdout || '[]')) add('shellcheck', x.file, x.line, 'SC' + x.code, x.message, x.level);
    ran.shellcheck = 'ok';
  }

  if (!(await available('entropy'))) ran.entropy = 'unavailable';
  else {
    const r = await sh(['entropy', 'check', '--base', ctx.baseRefOid], { allowFail: true });
    writeFileSync(join(outDir, 'entropy.txt'), r.stdout + r.stderr);
    ran.entropy = 'ok (exit ' + r.code + ', see entropy.txt)';
  }

  const result = { head, ran, findings: found };
  writeFileSync(join(outDir, 'scan.json'), JSON.stringify(result, null, 2));
  return { head, ran, total: found.length, inDiff: found.filter((f) => f.inDiff).length };
}

async function post(pr: string, outDir: string, findingsPath: string, summaryPath: string, go: boolean) {
  const ctx = JSON.parse(readFileSync(join(outDir, 'context.json'), 'utf8'));
  const live = JSON.parse((await sh(['gh', 'pr', 'view', pr, '--json', 'headRefOid'])).stdout).headRefOid;
  if (live !== ctx.headRefOid) throw new Error('PR head moved to ' + live + ' since context was taken; rerun context and re-check findings');
  const findings = validateFindings(JSON.parse(readFileSync(findingsPath, 'utf8')));
  const payload = reviewPayload(findings, ctx.validLines, ctx.headRefOid, readFileSync(summaryPath, 'utf8'));
  const file = join(outDir, 'review-payload.json');
  writeFileSync(file, JSON.stringify(payload, null, 2));
  if (!go) return { dryRun: true, payload: file, inline: payload.comments.length };
  const r = await sh(['gh', 'api', '--method', 'POST', 'repos/' + ctx.nwo + '/pulls/' + ctx.number + '/reviews', '--input', file]);
  return { posted: JSON.parse(r.stdout).html_url, inline: payload.comments.length };
}

interface Thread { id: number; path: string; line: number | null; author: string; body: string; inReplyTo: number | null; reactions: Record<string, number> }

async function harvest(pr: string) {
  const nwo = JSON.parse((await sh(['gh', 'repo', 'view', '--json', 'nameWithOwner'])).stdout).nameWithOwner;
  const num = JSON.parse((await sh(['gh', 'pr', 'view', pr, '--json', 'number'])).stdout).number;
  const raw = JSON.parse((await sh(['gh', 'api', '--paginate', '--slurp', 'repos/' + nwo + '/pulls/' + num + '/comments?per_page=100'])).stdout).flat();
  const comments: Thread[] = raw.map((c: any) => ({
    id: c.id, path: c.path, line: c.line ?? c.original_line ?? null, author: c.user?.login ?? '?', body: c.body,
    inReplyTo: c.in_reply_to_id ?? null,
    reactions: Object.fromEntries(Object.entries(c.reactions ?? {}).filter(([k, v]) => !['url', 'total_count'].includes(k) && Number(v) > 0)),
  }));
  const roots = comments.filter((c) => c.inReplyTo === null);
  return roots
    .map((root) => {
      const marker = new RegExp(MARKER + ':(\\S+) class=(\\S+)').exec(root.body);
      const replies = comments.filter((c) => c.inReplyTo === root.id).map((c) => ({ author: c.author, body: c.body.slice(0, 1500) }));
      return {
        source: marker ? 'iron' : root.author,
        findingId: marker?.[1] ?? null,
        class: marker?.[2]?.replace(/_/g, ' ') ?? null,
        path: root.path, line: root.line,
        comment: root.body.replace(/<!--[\s\S]*?-->/g, '').slice(0, 2000),
        reactions: root.reactions, replies,
      };
    })
    .filter((t) => t.source !== 'iron' || t.replies.length > 0 || Object.keys(t.reactions).length > 0);
}

async function reply(pr: string, repliesPath: string, go: boolean) {
  const replies: Record<string, string> = JSON.parse(readFileSync(repliesPath, 'utf8'));
  const nwo = JSON.parse((await sh(['gh', 'repo', 'view', '--json', 'nameWithOwner'])).stdout).nameWithOwner;
  const num = JSON.parse((await sh(['gh', 'pr', 'view', pr, '--json', 'number'])).stdout).number;
  const raw = JSON.parse((await sh(['gh', 'api', '--paginate', '--slurp', 'repos/' + nwo + '/pulls/' + num + '/comments?per_page=100'])).stdout).flat();
  const threadOf = new Map<string, number>();
  for (const c of raw) {
    if (c.in_reply_to_id) continue;
    for (const m of String(c.body).matchAll(new RegExp(MARKER + ':(\\S+) class=', 'g'))) threadOf.set(m[1], c.id);
  }
  const missing = Object.keys(replies).filter((id) => !threadOf.has(id));
  if (missing.length) throw new Error('no inline thread for: ' + missing.join(', '));
  const planned = Object.entries(replies).map(([id, body]) => ({ id, thread: threadOf.get(id)!, body }));
  if (!go) return { dryRun: true, planned };
  const posted = [];
  for (const p of planned) {
    const r = await sh(['gh', 'api', '--method', 'POST', 'repos/' + nwo + '/pulls/' + num + '/comments/' + p.thread + '/replies', '-f', 'body=' + p.body]);
    posted.push({ id: p.id, url: JSON.parse(r.stdout).html_url });
  }
  return posted;
}

if (import.meta.main) {
  const [cmd, pr, ...rest] = Bun.argv.slice(2);
  const flag = (name: string) => { const i = rest.indexOf(name); return i >= 0 ? rest[i + 1] : undefined; };
  const outDir = flag('--out') ?? join(process.env.TMPDIR ?? '/tmp', 'iron-pr-review', String(pr));
  const usage = 'usage: pr-review.ts context|scan|post|reply|harvest <pr> [--out dir] [--findings f.json --summary s.md] [--replies r.json] [--go]';
  if (!cmd || !pr) { console.error(usage); process.exit(64); }
  const run = {
    context: () => prContext(pr, outDir).then((c) => ({ out: outDir, head: c.headRefOid, base: c.baseRefOid, files: c.files.length })),
    scan: () => scan(pr, outDir),
    post: () => post(pr, outDir, flag('--findings') ?? join(outDir, 'findings.json'), flag('--summary') ?? join(outDir, 'summary.md'), rest.includes('--go')),
    harvest: () => harvest(pr),
    reply: () => reply(pr, flag('--replies') ?? join(outDir, 'replies.json'), rest.includes('--go')),
  }[cmd];
  if (!run) { console.error(usage); process.exit(64); }
  run().then((r) => console.log(JSON.stringify(r, null, 2))).catch((e) => { console.error(String(e.message ?? e)); process.exit(1); });
}
