use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use iron_stack::{backup, drift, evolve, graph, hooks, import, install, intelligence, mcp, migrate, native, output, refresh, service, sleep, store::{self, Store}, ui};
use serde_json::json;
use std::{
    io::{self, Write},
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    name = "iron",
    version,
    about = "Local memory retrieval, reinforcement, and cross-session linking for Iron Stack"
)]
struct Cli {
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },
    Context(ContextArgs),
    Mcp {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        cavemem_db: Option<PathBuf>,
    },
    Ui {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 7420)]
        port: u16,
    },
    Evolve {
        #[command(subcommand)]
        command: EvolveCommand,
    },
    /// Handle agent lifecycle hooks (`iron hook pre-read` or `iron hook <agent> <event>`).
    Hook {
        /// Agent dialect (`claude|codex|antigravity|gemini|cursor|opencode|auto`) or shorthand event (`pre-read`).
        first: String,
        /// Hook event (`pre-tool-use|post-tool-use|user-prompt-submit|session-start`).
        second: Option<String>,
    },
    /// Configure MCP and lifecycle hooks across installed AI coding agents.
    Install {
        #[arg(long = "agent")]
        agents: Vec<String>,
        #[arg(long, conflicts_with = "hooks_only")]
        no_hooks: bool,
        #[arg(long, conflicts_with = "no_hooks")]
        hooks_only: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Remove Iron Stack config entries or restore byte-exact `.iron.bak` backups.
    Uninstall {
        #[arg(long = "agent")]
        agents: Vec<String>,
        #[arg(long)]
        hooks_only: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        home: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
struct DecideArgs {
    #[arg(required = true)]
    ids: Vec<String>,
    #[arg(long)]
    claude_root: Option<PathBuf>,
    #[arg(long)]
    claude_json: Option<PathBuf>,
}

const IRON_HOST_ENV: &str = "IRON_HOST";
const IRON_EVOLVE_DIR_ENV: &str = "IRON_EVOLVE_DIR";

#[derive(Subcommand)]
enum UpstreamCommand {
    Scan {
        #[arg(long, default_value_t = 30)]
        since_days: u64,
        #[arg(long)]
        claude_root: Option<PathBuf>,
    },
    List,
    Show {
        fingerprint: String,
    },
    Enable,
    Disable,
    Dismiss {
        fingerprint: String,
    },
    Send {
        fingerprint: String,
        #[arg(long)]
        confirm: String,
    },
}

#[derive(Subcommand)]
enum TrialCommand {
    Propose {
        #[arg(long)]
        title: String,
        #[arg(long)]
        text: String,
    },
    Start {
        id: String,
        #[arg(long)]
        sha: String,
    },
    Stop {
        id: String,
    },
    List,
    Inject {
        #[arg(long)]
        session: String,
    },
    Score {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        decide: bool,
    },
}

#[derive(Subcommand)]
enum EvolveCommand {
    Clean {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        claude_json: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        days: u64,
        #[arg(long, default_value_t = 20)]
        min_sessions: usize,
    },
    Proposals {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = output::DEFAULT_BUDGET)]
        max_bytes: usize,
    },
    Accept(DecideArgs),
    Reject(DecideArgs),
    Upstream {
        #[command(subcommand)]
        command: UpstreamCommand,
        #[arg(long, global = true)]
        dir: Option<PathBuf>,
    },
    Trial {
        #[command(subcommand)]
        command: TrialCommand,
        #[arg(long, global = true)]
        dir: Option<PathBuf>,
        #[arg(long, global = true)]
        host: Option<String>,
    },
    Cost {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        since_days: u64,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = output::DEFAULT_BUDGET)]
        max_bytes: usize,
    },
}

#[derive(Subcommand)]
enum MemoryCommand {
    Backup {
        #[arg(long)]
        output: PathBuf,
    },
    Export {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "native", value_parser = ["native", "summaries"])]
        scope: String,
    },
    Remember {
        #[arg(long)]
        title: String,
        #[arg(long)]
        content: String,
        #[arg(long)]
        project: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long = "supersedes")]
        supersedes: Vec<String>,
    },
    Feedback {
        id: String,
        #[arg(long, value_parser = ["helpful", "outdated", "contradicted"])]
        outcome: String,
        #[arg(long)]
        superseded_by: Option<String>,
    },
    Link,
    Sleep {
        #[arg(long)]
        repos_root: Option<PathBuf>,
    },
    AuditDrift {
        #[arg(long)]
        project: String,
        #[arg(long)]
        repo: PathBuf,
    },
    Doctor {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        repos_root: Option<PathBuf>,
    },
    Recall {
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        session: String,
    },
    Outcome {
        #[arg(long, value_parser = ["pass", "fail", "correction"])]
        outcome: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long = "id")]
        ids: Vec<String>,
        #[arg(long)]
        note: Option<String>,
    },
    MergeProject {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        exact: bool,
        #[arg(long)]
        no_alias: bool,
    },
    Consolidate {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 3)]
        min_occurrences: usize,
        #[arg(long, default_value_t = 15)]
        limit: usize,
    },
    Migrate {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        archive_output: Option<PathBuf>,
    },
    Import {
        #[arg(long)]
        claude_root: Option<PathBuf>,
        #[arg(long)]
        cavemem_db: Option<PathBuf>,
        #[arg(long)]
        native_jsonl: Option<PathBuf>,
    },
    Search(SearchArgs),
    Get {
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 4000)]
        max_bytes: usize,
        #[arg(long)]
        section: Option<String>,
    },
    Related {
        id: String,
        #[arg(long)]
        relation: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long, default_value_t = 4000)]
        max_bytes: usize,
    },
    Graph {
        #[command(subcommand)]
        command: GraphCommand,
    },
    Stats,
}

#[derive(Args)]
struct GraphQueryArgs {
    #[arg(long)]
    repo: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long, default_value_t = graph::DEFAULT_MAX_BYTES)]
    max_bytes: usize,
}

#[derive(Subcommand)]
enum GraphCommand {
    Refresh,
    Touch {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Suggest {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        safe: bool,
    },
    Changes {
        #[arg(long, default_value_t = 7)]
        since: u64,
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    WhoCalls {
        query: String,
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    Impact {
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    Fog {
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    Contracts {
        #[arg(long)]
        mismatches: bool,
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    Verify {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        sha: Option<String>,
    },
    Unverified {
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    StaleMemories {
        #[command(flatten)]
        opts: GraphQueryArgs,
    },
    Tests {
        files: Vec<PathBuf>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Check hexagonal/DDD layer import rules from `.iron/architecture.json` (diff-scoped by default).
    Arch {
        files: Vec<PathBuf>,
        #[arg(long)]
        repo: Option<String>,
        /// Scan entire files instead of only newly added git-diff lines.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct SearchArgs {
    query: String,
    #[arg(long, conflicts_with = "repo")]
    project: Option<String>,
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    strict_project: bool,
    #[arg(long, default_value_t = 10)]
    limit: usize,
    #[arg(long, default_value_t = 4000)]
    max_bytes: usize,
    #[arg(long, value_parser=["all", "curated", "history", "native", "archive"])]
    source: Option<String>,
}

#[derive(Args)]
struct ContextArgs {
    #[command(flatten)]
    search: SearchArgs,
    #[arg(long, default_value="developer", value_parser=["developer", "reviewer", "verifier"])]
    role: String,
}

impl SearchArgs {
    fn request(self, role: Option<String>) -> Result<service::SearchRequest> {
        let project = match self.repo {
            Some(repo) => Some(import::project_for_repo(&repo)?),
            None => self.project,
        };
        Ok(service::SearchRequest {
            query: self.query,
            project,
            strict_project: self.strict_project,
            limit: Some(self.limit),
            max_bytes: Some(self.max_bytes),
            role,
            source: self.source,
        })
    }
}

fn default_db() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is unset; supply --db")?;
    Ok(PathBuf::from(home).join(".local/share/iron/memory.db"))
}

fn home_path(relative: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is unset; pass the path explicitly")?).join(relative))
}

fn run_evolve(db: &std::path::Path, command: EvolveCommand) -> Result<()> {
    let text = match command {
        EvolveCommand::Clean { claude_root, claude_json, days, min_sessions } => {
            let claude_root = claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
            let claude_json = claude_json.map(Ok).unwrap_or_else(|| home_path(".claude.json"))?;
            let query = evolve::clean::CleanQuery { claude_root: &claude_root, claude_json: &claude_json, window_days: days, min_sessions };
            output::encode(&evolve::clean::clean(db, &query)?)?
        }
        EvolveCommand::Proposals { claude_root, all, max_bytes } => {
            output::validate_budget(max_bytes)?;
            let claude_root = claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
            evolve::clean::render_proposals(db, &claude_root, all, max_bytes)?
        }
        EvolveCommand::Accept(args) => decide_proposals(db, args, true)?,
        EvolveCommand::Reject(args) => decide_proposals(db, args, false)?,
        EvolveCommand::Trial { command, dir, host } => run_trial(db, command, dir, host)?,
        EvolveCommand::Upstream { command, dir } => run_upstream(db, command, dir)?,
        EvolveCommand::Cost { claude_root, since_days, project, json, max_bytes } => {
            run_cost(db, claude_root, since_days, project, json, max_bytes)?
        }
    };
    io::stdout().write_all(text.as_bytes())?;
    Ok(())
}

fn decide_proposals(db: &std::path::Path, args: DecideArgs, accept: bool) -> Result<String> {
    let claude_root = args.claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
    let claude_json = args.claude_json.map(Ok).unwrap_or_else(|| home_path(".claude.json"))?;
    output::encode(&evolve::clean::decide(db, &claude_root, &claude_json, &args.ids, accept)?)
}

fn local_host() -> String {
    std::env::var(IRON_HOST_ENV)
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_owned()))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

fn iron_version() -> String {
    use clap::CommandFactory;
    Cli::command().get_version().unwrap_or_default().to_owned()
}

fn evolve_dir(dir: Option<PathBuf>) -> Result<PathBuf> {
    match dir.or_else(|| std::env::var_os(IRON_EVOLVE_DIR_ENV).map(PathBuf::from)) {
        Some(dir) => Ok(dir),
        None => home_path(".claude/evolve"),
    }
}

fn run_upstream(db: &std::path::Path, command: UpstreamCommand, dir: Option<PathBuf>) -> Result<String> {
    use evolve::{upstream::Sources, upstream_detect as detect, upstream_submit as submit};
    let dir = evolve_dir(dir)?;
    let _lock = submit::lock(&dir)?;
    let mut store = submit::load(&dir)?;
    let now = evolve::trial::now_secs();
    let text = match command {
        UpstreamCommand::Scan { since_days, claude_root } => {
            let claude_root = claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
            let graph_db = graph::graph_db_path(db);
            let proposals = evolve::clean::proposals_path(db).ok();
            let sources = Sources { claude_root: &claude_root, evolve_dir: &dir, graph_db: graph_db.as_deref(), proposals_file: proposals.as_deref(), since_days };
            let findings = detect::detect(&sources)?;
            let added = submit::add_findings(&mut store, &findings, &iron_version(), now);
            format!("found {} patterns, {added} new reports (nothing was sent)\n{}", findings.len(), submit::render_list(&store))
        }
        UpstreamCommand::List => submit::render_list(&store),
        UpstreamCommand::Show { fingerprint } => submit::show(&store, &fingerprint)?,
        UpstreamCommand::Enable | UpstreamCommand::Disable => {
            store.enabled = matches!(command, UpstreamCommand::Enable);
            submit::render_list(&store)
        }
        UpstreamCommand::Dismiss { fingerprint } => {
            submit::dismiss(&mut store, &fingerprint)?;
            submit::render_list(&store)
        }
        UpstreamCommand::Send { fingerprint, confirm } => match submit::send(&mut store, &fingerprint, &confirm, &submit::GhCli, now)? {
            submit::SendOutcome::Created(n) => format!("opened issue #{n} on {}\n", submit::UPSTREAM_REPO),
            submit::SendOutcome::Upvoted(n) => format!("issue #{n} already reports this; added a +1\n"),
            submit::SendOutcome::Link(url) => format!("gh is not available; open this link to file the report yourself:\n{url}\n"),
        },
    };
    submit::save(&dir, &store)?;
    Ok(text)
}

fn run_trial(db: &std::path::Path, command: TrialCommand, dir: Option<PathBuf>, host: Option<String>) -> Result<String> {
    use evolve::trial;
    let dir = evolve_dir(dir)?;
    let host = host.unwrap_or_else(local_host);
    Ok(match command {
        TrialCommand::Propose { title, text } => output::encode(&serde_json::to_value(trial::propose(&dir, &title, &text)?)?)?,
        TrialCommand::Start { id, sha } => output::encode(&serde_json::to_value(trial::start(&dir, &id, &sha)?)?)?,
        TrialCommand::Stop { id } => output::encode(&serde_json::to_value(trial::stop(&dir, &id)?)?)?,
        TrialCommand::List => trial::render_list(&dir)?,
        TrialCommand::Inject { session } => trial::inject(&dir, &session, &host)?,
        TrialCommand::Score { claude_root, decide } => {
            let claude_root = claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
            output::encode(&trial::score(&dir, &host, &claude_root, db, decide)?)?
        }
    })
}

fn local_utc_offset_secs() -> i64 {
    let Ok(out) = std::process::Command::new("date").arg("+%z").output() else { return 0 };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let (sign, digits) = match text.split_at_checked(1) {
        Some(("-", rest)) => (-1, rest),
        Some(("+", rest)) => (1, rest),
        _ => return 0,
    };
    let hours: i64 = digits.get(..2).and_then(|h| h.parse().ok()).unwrap_or(0);
    let minutes: i64 = digits.get(2..4).and_then(|m| m.parse().ok()).unwrap_or(0);
    sign * (hours * 3600 + minutes * 60)
}

fn run_cost(
    db: &std::path::Path,
    claude_root: Option<PathBuf>,
    since_days: u64,
    project: Option<String>,
    json: bool,
    max_bytes: usize,
) -> Result<String> {
    output::validate_budget(max_bytes)?;
    let claude_root = claude_root.map(Ok).unwrap_or_else(|| home_path(".claude"))?;
    let query = evolve::cost::CostQuery {
        claude_root: &claude_root,
        since_days,
        project: project.as_deref(),
        weights: evolve::cost::CostWeights::default(),
        utc_offset_secs: local_utc_offset_secs(),
    };
    let report = evolve::cost::report(&query, db)?;
    Ok(if json { output::encode(&report)? } else { evolve::cost::render_text(&report, max_bytes) })
}

fn run_graph(db: &std::path::Path, command: GraphCommand) -> Result<()> {
    let text = match command {
        GraphCommand::Refresh => output::encode(&graph::refresh(db)?)?,
        GraphCommand::Touch { paths, json } => {
            let report = graph::touch(db, &paths)?;
            if json {
                output::encode(&report.json_value)?
            } else {
                report.impact_text
            }
        }
        GraphCommand::Suggest { apply, safe } => {
            output::encode(&graph::run_suggest(db, apply, safe)?)?
        }
        GraphCommand::Changes { since, opts } => graph::query_changes(
            db,
            since,
            opts.repo.as_deref(),
            opts.limit,
            opts.max_bytes,
        )?,
        GraphCommand::WhoCalls { query, opts } => {
            graph::query_who_calls(db, &query, opts.repo.as_deref(), opts.limit, opts.max_bytes)?
        }
        GraphCommand::Impact { file, opts } => {
            graph::query_impact(db, &file, opts.repo.as_deref(), opts.limit, opts.max_bytes)?
        }
        GraphCommand::Fog { opts } => {
            graph::query_fog(db, opts.repo.as_deref(), opts.limit, opts.max_bytes)?
        }
        GraphCommand::Contracts { mismatches, opts } => graph::query_contracts(
            db,
            opts.repo.as_deref(),
            mismatches,
            opts.limit,
            opts.max_bytes,
        )?,
        GraphCommand::Verify { repo, sha } => {
            output::encode(&graph::verify(db, &repo, sha.as_deref())?)?
        }
        GraphCommand::Unverified { opts } => {
            graph::query_unverified(db, opts.repo.as_deref(), opts.limit, opts.max_bytes)?
        }
        GraphCommand::StaleMemories { opts } => {
            graph::query_stale_memories(db, opts.repo.as_deref(), opts.limit, opts.max_bytes)?
        }
        GraphCommand::Tests { files, repo, json } => {
            graph::query_tests(db, &files, repo.as_deref(), json)?
        }
        GraphCommand::Arch {
            files,
            repo,
            all,
            json,
        } => graph::query_arch(db, &files, repo.as_deref(), !all, json)?,
    };
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn run_readonly_memory(db: &std::path::Path, command: MemoryCommand) -> Result<serde_json::Value> {
    let store =
        Store::open(db, false).context("cannot open Iron index; run memory import first")?;
    match command {
        MemoryCommand::Search(args) => {
            service::search_with_archive(&store, Some(db), args.request(None)?)
        }
        MemoryCommand::Get {
            id,
            offset,
            max_bytes,
            section,
        } => service::get_with_archive(
            &store,
            Some(db),
            service::GetRequest {
                id,
                offset,
                max_bytes: Some(max_bytes),
                section,
            },
        ),
        MemoryCommand::Related {
            id,
            relation,
            limit,
            max_bytes,
        } => service::related(
            &store,
            service::RelatedRequest {
                id,
                relation,
                limit: Some(limit),
                max_bytes: Some(max_bytes),
            },
        ),
        MemoryCommand::Consolidate {
            project,
            min_occurrences,
            limit,
        } => store.consolidate(project.as_deref(), min_occurrences, limit),
        MemoryCommand::Export { output, scope } => native::export_jsonl(&store, &output, &scope),
        MemoryCommand::Stats => store.stats(),
        MemoryCommand::Import { .. }
        | MemoryCommand::Remember { .. }
        | MemoryCommand::Feedback { .. }
        | MemoryCommand::Link
        | MemoryCommand::MergeProject { .. }
        | MemoryCommand::Migrate { .. }
        | MemoryCommand::Backup { .. }
        | MemoryCommand::Sleep { .. }
        | MemoryCommand::AuditDrift { .. }
        | MemoryCommand::Doctor { .. }
        | MemoryCommand::Recall { .. }
        | MemoryCommand::Graph { .. }
        | MemoryCommand::Outcome { .. } => unreachable!(),
    }
}

fn run_service_command(db: &std::path::Path, command: Command) -> Result<Option<Command>> {
    match command {
        Command::Mcp { claude_root, cavemem_db } => {
            relabel_legacy_history_before_serving(db);
            if claude_root.is_some() || cavemem_db.is_some() {
                refresh::run(db, claude_root.as_deref(), cavemem_db.as_deref(), None)?;
            }
            mcp::serve(db).map(|()| None)
        }
        Command::Ui { host, port } => {
            relabel_legacy_history_before_serving(db);
            ui::serve(db, &host, port).map(|()| None)
        }
        Command::Memory { command: MemoryCommand::Graph { command } } => run_graph(db, command).map(|()| None),
        Command::Evolve { command } => run_evolve(db, command).map(|()| None),
        Command::Hook { first, second } => {
            let (agent, event) = match second {
                Some(ev) => (first, ev),
                None => ("auto".to_owned(), first),
            };
            let mut stdin = io::stdin().lock();
            if let Some(val) = hooks::run_from_reader(db, &agent, &event, &mut stdin)? {
                io::stdout()
                    .lock()
                    .write_all(output::encode(&val)?.as_bytes())?;
            }
            Ok(None)
        }
        other => Ok(Some(other)),
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Install {
            agents,
            no_hooks,
            hooks_only,
            dry_run,
            binary,
            home,
        } => {
            let opts = build_install_options(agents, !no_hooks, hooks_only, dry_run, binary, home)?;
            let result = install::run_install(&opts)?;
            io::stdout()
                .lock()
                .write_all(output::encode(&result)?.as_bytes())?;
            Ok(())
        }
        Command::Uninstall {
            agents,
            hooks_only,
            dry_run,
            home,
        } => {
            let opts = build_install_options(agents, false, hooks_only, dry_run, None, home)?;
            let result = install::run_uninstall(&opts)?;
            io::stdout()
                .lock()
                .write_all(output::encode(&result)?.as_bytes())?;
            Ok(())
        }
        command => {
            let db = cli.db.map(Ok).unwrap_or_else(default_db)?;
            let Some(command) = run_service_command(&db, command)? else {
                return Ok(());
            };
            run_with_db(db, command)
        }
    }
}

fn run_with_db(db: PathBuf, command: Command) -> Result<()> {
    let result = match command {
        Command::Memory {
            command: MemoryCommand::Backup { output },
        } => backup::run(&db, &output)?,
        Command::Memory {
            command:
                MemoryCommand::Migrate {
                    from,
                    output,
                    archive_output,
                },
        } => migrate::migrate_store(&from, &output, archive_output.as_deref())?,
        Command::Memory {
            command:
                MemoryCommand::Remember {
                    title,
                    content,
                    project,
                    kind,
                    agent,
                    supersedes,
                },
        } => native::remember(
            &db,
            native::RememberRequest {
                title,
                content,
                project,
                kind,
                agent,
                supersedes,
            },
        )?,
        Command::Memory {
            command:
                MemoryCommand::Feedback {
                    id,
                    outcome,
                    superseded_by,
                },
        } => native::feedback(
            &db,
            native::FeedbackRequest {
                id,
                outcome,
                superseded_by,
            },
        )?,
        Command::Memory {
            command:
                MemoryCommand::MergeProject {
                    from,
                    to,
                    exact,
                    no_alias,
                },
        } => native::merge_projects(
            &db,
            native::MergeProjectsRequest {
                from,
                to,
                include_subpaths: !exact,
                save_alias: !no_alias,
            },
        )?,
        Command::Memory {
            command: MemoryCommand::Link,
        } => {
            let mut store = Store::open(&db, true)?;
            let built = store.rebuild_auto_links()?;
            json!({"auto_links_built": built})
        }
        Command::Memory {
            command: MemoryCommand::Sleep { repos_root },
        } => sleep::run(&db, repos_root.as_deref())?,
        Command::Memory {
            command: MemoryCommand::AuditDrift { project, repo },
        } => drift::audit_and_save_drift(&db, &project, &repo)?,
        Command::Memory {
            command:
                MemoryCommand::Doctor {
                    claude_root,
                    repos_root,
                },
        } => {
            let claude_root = claude_root.or_else(|| home_path(".claude").ok());
            drift::run_doctor(&db, claude_root.as_deref(), repos_root.as_deref())?
        }
        Command::Memory {
            command:
                MemoryCommand::Outcome {
                    outcome,
                    project,
                    ids,
                    note,
                },
        } => intelligence::record_outcome(&db, &outcome, project.as_deref(), &ids, note.as_deref())?,
        Command::Memory {
            command: MemoryCommand::Recall { path, session },
        } => intelligence::record_file_recall(&db, &session, &path)?,
        Command::Memory {
            command:
                MemoryCommand::Import {
                    claude_root,
                    cavemem_db,
                    native_jsonl,
                },
        } => refresh::run(
            &db,
            claude_root.as_deref(),
            cavemem_db.as_deref(),
            native_jsonl.as_deref(),
        )?,
        Command::Memory { command } => run_readonly_memory(&db, command)?,
        Command::Context(args) => {
            let store = Store::open(&db, false)
                .context("cannot open Iron index; run memory import first")?;
            service::search_with_archive(&store, Some(&db), args.search.request(Some(args.role))?)?
        }
        Command::Mcp { .. }
        | Command::Ui { .. }
        | Command::Evolve { .. }
        | Command::Hook { .. }
        | Command::Install { .. }
        | Command::Uninstall { .. } => unreachable!(),
    };
    io::stdout()
        .lock()
        .write_all(output::encode(&result)?.as_bytes())?;
    Ok(())
}

fn build_install_options(
    agents: Vec<String>,
    with_hooks: bool,
    hooks_only: bool,
    dry_run: bool,
    binary: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<install::InstallOptions> {
    let mut parsed_agents = Vec::new();
    for raw in agents {
        if raw.trim().eq_ignore_ascii_case("all") {
            parsed_agents.extend(install::TargetAgent::ALL);
        } else {
            parsed_agents.push(install::TargetAgent::parse(&raw)?);
        }
    }
    let home = match home {
        Some(h) => h,
        None => std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME environment variable is not set; pass --home")?,
    };
    let binary = match binary {
        Some(b) => b,
        None => std::env::current_exe().context("cannot determine current iron binary path")?,
    };
    Ok(install::InstallOptions {
        home,
        binary,
        agents: parsed_agents,
        with_hooks,
        hooks_only,
        dry_run,
    })
}

fn relabel_legacy_history_before_serving(db: &std::path::Path) {
    for index in [db.to_path_buf(), db.with_file_name("archive.db")] {
        if let Err(error) = store::relabel_legacy_history_in_place(&index) {
            eprintln!("iron: history relabel skipped for {}: {error:#}", index.display());
        }
    }
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("{}", json!({"error": format!("{error:#}")}));
        std::process::exit(1);
    }
}
