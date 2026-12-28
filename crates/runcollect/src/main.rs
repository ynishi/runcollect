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
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use runcollect::app::{
    Clock, EventStore, collect, diagnose, export_runchart, publish_snapshot, record_event,
};
use runcollect::domain::{ProcessEventKind, build_process_timeline, new_process_timeline};
use runcollect::infra::{
    CollectedBundle, FileSnapshotSink, FixedClock, GitCliSource, JsonlEventStore, JsonlTokenSource,
    PriceTable, SystemClock, format_doctor_json, format_event_json, format_runchart_jsonl,
    read_bundle, write_bundle,
};

const SECS_PER_DAY: u64 = 86_400;
const DEFAULT_FALLBACK_WINDOW_SECS: u64 = 14_400;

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
        /// Path to the local Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Repository slug (e.g. `owner/name`); inferred from `origin` if omitted.
        #[arg(long)]
        repo_name: Option<String>,
        /// Optional path to a `tokenprobe` JSONL ledger file.
        #[arg(long)]
        ledger: Option<PathBuf>,
        /// Optional path to a JSON model price table for fallback cost estimation.
        #[arg(long)]
        prices: Option<PathBuf>,
        /// Output directory where `bundle.json` will be written.
        #[arg(long)]
        out: PathBuf,
        /// Time-window fallback lookback duration in seconds.
        #[arg(long, default_value_t = DEFAULT_FALLBACK_WINDOW_SECS)]
        fallback_window_secs: u64,
        /// Post-merge rework detection window in days.
        #[arg(long, default_value_t = 7)]
        rework_window_days: u64,
        /// Treat any subsequent commit touching an overlapping file within the rework window as rework.
        #[arg(long, default_value_t = false)]
        rework_by_file_overlap: bool,
        /// Query GitHub Actions runs via `gh run list` to populate `ci_first_pass`.
        #[arg(long, default_value_t = false)]
        gh_ci: bool,
    },
    /// Export collected work units and ledger into `runchart` JSONL (`v = 1`).
    Export {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
        /// Optional output JSONL file path; prints to stdout if omitted.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Generate an allowlist-only, leak-checked public snapshot JSON file.
    Snapshot {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
        /// Allowed public repository slug(s); may be repeated.
        #[arg(long = "allow-repo", required = true)]
        allow_repos: Vec<String>,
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
    /// Diagnose attribution coverage and token/cost conservation for a bundle.
    Doctor {
        /// Input directory containing `bundle.json`.
        #[arg(long = "in")]
        input_dir: PathBuf,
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
        /// Repository slug to which this event applies.
        #[arg(long)]
        repo: String,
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Collect {
            repo,
            repo_name,
            ledger,
            prices,
            out,
            fallback_window_secs,
            rework_window_days,
            rework_by_file_overlap,
            gh_ci,
        } => {
            let resolved_repo = repo_name.unwrap_or_else(|| GitCliSource::infer_repo_name(&repo));
            let rework_window_secs = rework_window_days.saturating_mul(SECS_PER_DAY);
            let git_source = GitCliSource::new(&repo, resolved_repo.clone(), rework_window_secs)
                .with_gh_ci(gh_ci)
                .with_rework_by_file_overlap(rework_by_file_overlap);
            let mut token_source = JsonlTokenSource::new(ledger).with_repo(resolved_repo.clone());
            if let Some(prices_path) = prices {
                let table = PriceTable::from_file(&prices_path).with_context(|| {
                    format!("failed to load price table from {}", prices_path.display())
                })?;
                token_source = token_source.with_prices(table);
            }

            let facts = collect(fallback_window_secs, &git_source, &token_source)
                .context("failed to collect work facts")?;
            let doctor = diagnose(&facts.ledger);
            let bundle = CollectedBundle {
                repo: resolved_repo,
                work_units: facts.work_units,
                ledger: facts.ledger,
                doctor,
            };
            let bundle_path = write_bundle(&out, &bundle)
                .with_context(|| format!("failed to write bundle in {}", out.display()))?;
            eprintln!(
                "collected {} work unit(s) and {} ledger row(s) -> {}",
                bundle.work_units.len(),
                bundle.ledger.rows.len(),
                bundle_path.display()
            );
            Ok(())
        }
        Commands::Export { input_dir, out } => {
            let bundle = read_bundle(&input_dir)
                .with_context(|| format!("failed to read bundle from {}", input_dir.display()))?;
            let export = export_runchart(&bundle.work_units, &bundle.ledger);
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
            allow_repos,
            events,
            out,
        } => {
            let bundle = read_bundle(&input_dir)
                .with_context(|| format!("failed to read bundle from {}", input_dir.display()))?;
            let timeline = match events {
                Some(events_path) => {
                    let store = JsonlEventStore::new(&events_path);
                    let raw_events = store.read_events().with_context(|| {
                        format!("failed to read events from {}", events_path.display())
                    })?;
                    build_process_timeline(raw_events)
                        .context("failed to build process timeline")?
                }
                None => new_process_timeline(),
            };
            let clock = SystemClock;
            let mut sink = FileSnapshotSink::new(&out);
            let summary = publish_snapshot(
                bundle.repo,
                &bundle.work_units,
                &bundle.ledger,
                &timeline,
                &allow_repos,
                &clock,
                &mut sink,
            )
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
        Commands::Doctor { input_dir } => {
            let bundle = read_bundle(&input_dir)
                .with_context(|| format!("failed to read bundle from {}", input_dir.display()))?;
            let report = diagnose(&bundle.ledger);
            let json = format_doctor_json(&report).context("failed to serialize doctor report")?;
            print!("{json}");
            if !report.conservation_ok {
                bail!("ledger conservation check failed");
            }
            Ok(())
        }
    }
}
