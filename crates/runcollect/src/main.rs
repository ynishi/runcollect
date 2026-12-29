//! The `runcollect` command: parses arguments, calls the library,
//! prints the result. Built only with the `cli` feature (on by default).
//!
//! The argument parser definition is the single source of truth for commands,
//! help text, and validation. Structured input is read from file arguments
//! rather than pasted into the command line.
//!
//! Usage, output formats, and exit codes are documented in the "Command line"
//! section of the library crate doc (`src/lib.rs`).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use runcollect::accounts::{Reading, draw_up};
use runcollect::app::{
    Clock, EventStore, FactStore, book_of, collect, diagnose, diagnose_repo, export_runchart,
    publish_snapshot, record_event, take_in,
};
use runcollect::domain::{
    CollectedFacts, ProcessEventKind, RepoName, build_process_timeline, new_process_timeline,
    new_repo_name, select_repo,
};
use runcollect::entry::MoveBook;
use runcollect::infra::{
    DEFAULT_FALLBACK_WINDOW_SECS, DEFAULT_REWORK_WINDOW_DAYS, FileSnapshotSink, FixedClock,
    GitCliSource, GitRepo, JsonlEventStore, JsonlFactStore, JsonlTokenSource, OutsideSource,
    SystemClock, format_accounts_json, format_doctor_json, format_event_json,
    format_overall_doctor_json, format_runchart_jsonl, format_samples_jsonl, read_bundle,
    read_charges, read_items, read_price_table, read_repo_list, write_bundle,
};
use runcollect::item::ItemId;
use runcollect::object::At;
use runcollect::period::UtcOffset;

#[derive(Debug, Parser)]
#[command(
    name = "runcollect",
    version,
    about = "Collect and attribute agent work facts for runchart and public IC dashboards"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Collect Git work units and token ledger rows into a normalized bundle.
    Collect {
        /// Path to the local Git repository, to collect one.
        #[arg(long, required_unless_present = "repos", conflicts_with = "repos")]
        repo: Option<PathBuf>,
        /// Path to a JSON list of repositories, to collect several at once.
        #[arg(long)]
        repos: Option<PathBuf>,
        /// Name of the repository (e.g. `owner/name`); inferred from `origin` if omitted.
        #[arg(long, value_parser = new_repo_name, conflicts_with = "repos")]
        repo_name: Option<RepoName>,
        /// Path to a `tokenprobe` JSONL ledger file; may be repeated.
        #[arg(long = "ledger")]
        ledgers: Vec<PathBuf>,
        /// Optional path to a JSON model price table, for the rows with no cost.
        #[arg(long)]
        prices: Option<PathBuf>,
        /// Output directory where `bundle.json` will be written.
        #[arg(long)]
        out: PathBuf,
        /// Time-window fallback lookback duration in seconds.
        #[arg(long, default_value_t = DEFAULT_FALLBACK_WINDOW_SECS, conflicts_with = "repos")]
        fallback_window_secs: u64,
        /// Post-merge rework detection window in days.
        #[arg(long, default_value_t = DEFAULT_REWORK_WINDOW_DAYS, conflicts_with = "repos")]
        rework_window_days: u64,
        /// Treat any subsequent commit touching an overlapping file within the rework window as rework.
        #[arg(long, default_value_t = false, conflicts_with = "repos")]
        rework_by_file_overlap: bool,
        /// Query GitHub Actions runs via `gh run list` for the CI results.
        #[arg(long, default_value_t = false, conflicts_with = "repos")]
        gh_ci: bool,
        /// Place rows that name no repository by time, as if all were for this repository.
        #[arg(long, default_value_t = false, conflicts_with = "repos")]
        untagged_by_time: bool,
    },
    /// Export the work units and rows of a repository into `runchart` JSONL (`v = 1`).
    Export {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
        /// Repository to export; can be omitted when the bundle has one.
        #[arg(long, value_parser = new_repo_name)]
        repo_name: Option<RepoName>,
        /// Optional output JSONL file path; prints to stdout if omitted.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Generate an allowlist-only, leak-checked public snapshot JSON file of a repository.
    Snapshot {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
        /// Repository to summarize; can be omitted when the bundle has one.
        #[arg(long, value_parser = new_repo_name)]
        repo_name: Option<RepoName>,
        /// Allowed public repository name(s); may be repeated.
        #[arg(long = "allow-repo", required = true, value_parser = new_repo_name)]
        allow_repos: Vec<RepoName>,
        /// Optional path to a process events JSONL file.
        #[arg(long)]
        events: Option<PathBuf>,
        /// Output path for the public snapshot JSON file.
        #[arg(long)]
        out: PathBuf,
    },
    /// Manage timestamped process events.
    Event {
        #[command(subcommand)]
        command: EventCommands,
    },
    /// Take in what git, GitHub and the ledgers say, and keep it.
    Intake {
        /// Path to the JSON Lines file the facts are kept in.
        #[arg(long)]
        facts: PathBuf,
        /// Path to a JSON list of repositories.
        #[arg(long)]
        repos: PathBuf,
        /// Path to a `tokenprobe` JSONL ledger file; may be repeated.
        #[arg(long = "ledger")]
        ledgers: Vec<PathBuf>,
    },
    /// Draw up the accounts from the facts that were taken in, as JSON.
    Accounts {
        /// Path to the JSON Lines file the facts are kept in.
        #[arg(long)]
        facts: PathBuf,
        /// Path to the JSON file of the management items.
        #[arg(long)]
        items: PathBuf,
        /// The id of the outcome item to read them by.
        #[arg(long)]
        by: String,
        /// The id of the valuation item: what a call is taken to cost.
        #[arg(long)]
        valued: String,
        /// Optional path to a JSON file of what was charged for periods.
        #[arg(long)]
        charges: Option<PathBuf>,
        /// Optional path to write records for `runchart` to: one trial for each object
        /// that counted as an outcome, and its verdicts.
        #[arg(long)]
        records: Option<PathBuf>,
        /// Unix time to draw them up as of; now if omitted.
        #[arg(long)]
        at: Option<u64>,
        /// The clock that days are cut by, as it is ahead of UTC, such as `+09:00`.
        #[arg(long, default_value = "+00:00", allow_hyphen_values = true, value_parser = utc_offset)]
        utc_offset: UtcOffset,
    },
    /// Diagnose the attribution coverage of a bundle.
    Doctor {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
        /// Repository to diagnose; the whole bundle if omitted.
        #[arg(long, value_parser = new_repo_name)]
        repo_name: Option<RepoName>,
    },
}

#[derive(Debug, Subcommand)]
enum EventCommands {
    /// Append a timestamped process event to a JSONL file.
    Add {
        /// Path to the process events JSONL file.
        #[arg(long)]
        events: PathBuf,
        /// Category of the process event.
        #[arg(long, value_enum)]
        kind: EventKindArg,
        /// Short non-empty title describing the change.
        #[arg(long)]
        title: String,
        /// Repository to which this event applies.
        #[arg(long, value_parser = new_repo_name)]
        repo: RepoName,
        /// Explicit Unix timestamp in seconds; defaults to current system time.
        #[arg(long)]
        at: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EventKindArg {
    Model,
    Jig,
    Process,
}

impl From<EventKindArg> for ProcessEventKind {
    fn from(kind: EventKindArg) -> Self {
        match kind {
            EventKindArg::Model => ProcessEventKind::ModelChange,
            EventKindArg::Jig => ProcessEventKind::JigChange,
            EventKindArg::Process => ProcessEventKind::ProcessChange,
        }
    }
}

fn load_bundle(input_dir: &Path) -> Result<CollectedFacts> {
    read_bundle(input_dir)
        .with_context(|| format!("failed to read bundle from {}", input_dir.display()))
}

fn utc_offset(text: &str) -> Result<UtcOffset, String> {
    UtcOffset::parse(text).ok_or_else(|| "give it as +hh:mm or -hh:mm, at most 14:00".to_owned())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Collect {
            repo,
            repos,
            repo_name,
            ledgers,
            prices,
            out,
            fallback_window_secs,
            rework_window_days,
            rework_by_file_overlap,
            gh_ci,
            untagged_by_time,
        } => {
            let git_repos = match (repo, repos) {
                (_, Some(list)) => read_repo_list(&list)?,
                (Some(path), None) => {
                    let name = match repo_name {
                        Some(name) => name,
                        None => GitCliSource::infer_repo_name(&path)?,
                    };
                    vec![GitRepo {
                        name,
                        path,
                        gh_ci,
                        rework_window_days,
                        rework_by_file_overlap,
                        fallback_window_secs,
                    }]
                }
                (None, None) => bail!("give --repo or --repos"),
            };
            let git_source = GitCliSource::new(git_repos);
            let mut token_source = JsonlTokenSource::new(ledgers);
            if let Some(prices_path) = prices {
                let table = read_price_table(&prices_path).with_context(|| {
                    format!("failed to load price table from {}", prices_path.display())
                })?;
                token_source = token_source.with_prices(table);
            }

            let facts = collect(untagged_by_time, &SystemClock, &git_source, &token_source)
                .context("failed to collect work facts")?;
            let bundle_path = write_bundle(&out, &facts)
                .with_context(|| format!("failed to write bundle in {}", out.display()))?;
            eprintln!(
                "collected {} repository(ies), {} work unit(s) and {} ledger row(s) -> {}",
                facts.repos().len(),
                facts.work_units().len(),
                facts.ledger().rows.len(),
                bundle_path.display()
            );
            Ok(())
        }
        Commands::Export {
            input_dir,
            repo_name,
            out,
        } => {
            let facts = load_bundle(&input_dir)?;
            let view = select_repo(&facts, repo_name.as_ref())
                .context("failed to choose a repository (--repo-name)")?;
            let export = export_runchart(&view);
            let jsonl =
                format_runchart_jsonl(&export).context("failed to serialize export JSONL")?;
            if let Some(out_path) = out {
                if let Some(parent) = out_path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("failed to create directory {}", parent.display())
                    })?;
                }
                fs::write(&out_path, jsonl)
                    .with_context(|| format!("failed to write {}", out_path.display()))?;
                eprintln!("exported runchart JSONL -> {}", out_path.display());
            } else {
                print!("{jsonl}");
            }
            Ok(())
        }
        Commands::Snapshot {
            input_dir,
            repo_name,
            allow_repos,
            events,
            out,
        } => {
            let facts = load_bundle(&input_dir)?;
            let view = select_repo(&facts, repo_name.as_ref())
                .context("failed to choose a repository (--repo-name)")?;
            let timeline = match events {
                Some(events_path) => {
                    let store = JsonlEventStore::new(&events_path);
                    let raw_events = store.read_existing_events().with_context(|| {
                        format!("failed to read events from {}", events_path.display())
                    })?;
                    build_process_timeline(raw_events)
                        .context("failed to build process timeline")?
                }
                None => new_process_timeline(),
            };
            let clock = SystemClock;
            let mut sink = FileSnapshotSink::new(&out);
            let summary = publish_snapshot(&view, &timeline, &allow_repos, &clock, &mut sink)
                .context("failed to publish public snapshot")?;
            eprintln!(
                "wrote public snapshot for {} ({} work units, {} events) -> {}",
                summary.repo,
                summary.work_unit_count,
                summary.event_count,
                out.display()
            );
            Ok(())
        }
        Commands::Event { command } => match command {
            EventCommands::Add {
                events,
                kind,
                title,
                repo,
                at,
            } => {
                let mut store = JsonlEventStore::new(&events);
                let existing = store.read_events().with_context(|| {
                    format!("failed to read existing events from {}", events.display())
                })?;
                let ts = at.unwrap_or_else(|| SystemClock.now_unix());
                let id = format!("evt-{ts}-{}", existing.len() + 1);
                let clock = FixedClock(ts);
                let event = record_event(id, kind.into(), title, repo, &clock, &mut store)
                    .context("failed to record process event")?;
                let json = format_event_json(&event).context("failed to serialize event")?;
                print!("{json}");
                Ok(())
            }
        },
        Commands::Intake {
            facts,
            repos,
            ledgers,
        } => {
            let repos = read_repo_list(&repos)?;
            let source = OutsideSource::new(repos, ledgers, At(SystemClock.now_unix()));
            let mut store = JsonlFactStore::new(&facts);
            let taken = take_in(&source, &mut store).context("failed to take the facts in")?;
            for of in taken {
                eprintln!(
                    "{:?}: {} new, {} changed, {} as before, {} in conflict",
                    of.added.stream,
                    of.new,
                    of.versions,
                    of.same,
                    of.conflicts.len()
                );
                for conflict in of.conflicts {
                    eprintln!("  conflict, not taken in: {conflict:?}");
                }
            }
            Ok(())
        }
        Commands::Accounts {
            facts,
            items,
            by,
            valued,
            charges,
            records,
            at,
            utc_offset,
        } => {
            let now = At(at.unwrap_or_else(|| SystemClock.now_unix()));
            let book = book_of(JsonlFactStore::new(&facts).read()?).as_of(now);
            let items = read_items(&items)?;
            let moves = MoveBook::default();
            let charges = charges.as_deref().map(read_charges).transpose()?;
            let reading = Reading {
                by: &ItemId(by),
                valued: &ItemId(valued),
                charges: charges.as_deref().unwrap_or_default(),
                now,
            };
            let accounts = draw_up(&book, &items, &moves, &reading)
                .map_err(|why| anyhow!("no accounts: {why:?}"))?;
            if let Some(path) = records {
                std::fs::write(&path, format_samples_jsonl(&accounts)?)
                    .with_context(|| format!("failed to write {}", path.display()))?;
            }
            print!("{}", format_accounts_json(&accounts, utc_offset)?);
            Ok(())
        }
        Commands::Doctor {
            input_dir,
            repo_name,
        } => {
            let facts = load_bundle(&input_dir)?;
            let json = match repo_name {
                Some(name) => {
                    let view = select_repo(&facts, Some(&name))
                        .context("failed to choose a repository (--repo-name)")?;
                    format_doctor_json(&diagnose_repo(&view))
                }
                None => format_overall_doctor_json(&diagnose(&facts)),
            }
            .context("failed to serialize doctor report")?;
            print!("{json}");
            Ok(())
        }
    }
}
