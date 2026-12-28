//! Collect and attribute agent work facts for `runchart` and public IC dashboards.
//!
//! `runcollect` joins token accounting entries (from `tokenprobe`), Git/GitHub
//! delivery and primary-source judgement facts, and timestamped process events
//! into normalized `WorkUnit` records. It converts those records into
//! `runchart` inputs (`trials` / `judgements`) and produces allowlist-only,
//! leak-checked JSON snapshots for public dashboards.
//!
//! This umbrella crate is the single package users depend on as a library
//! (`default-features = false`) and install as the `runcollect` CLI
//! (`cargo install runcollect`, enabled by the default `cli` feature).
//!
//! # Glossary
//!
//! - `WorkUnit`: a single unit of engineering work (typically keyed by
//!   repository and issue or pull request) aggregating commits, timestamps,
//!   cost allocations, and judgement facts.
//! - `CostAllocation`: token and cost summaries attributed to a `WorkUnit` with
//!   an explicit method (`ExplicitTag`, `TimeWindowFallback`, or `Unallocated`).
//! - `JudgementFact`: primary-source quality observations for a `WorkUnit`
//!   (first-pass CI status, review rounds, and post-merge rework).
//! - `ProcessEvent`: a timestamped record of a workflow, model, or tooling
//!   change used as a split point in time-series analysis.
//! - `PublicSnapshot`: an allowlist-only JSON payload combining work-unit
//!   summaries and `runchart` statistics for public dashboards.
//!
//! # Map
//!
//! - [`domain`]: pure types, attribution rules, rework detection rules, and
//!   public-snapshot allowlist rules (re-exported from `runcollect-core`).
//! - [`app`]: use cases and external port traits (re-exported from
//!   `runcollect-core`).
//! - [`infra`]: I/O adapters implementing the ports (`tokenprobe` JSONL,
//!   Git/GitHub metadata, event store, and JSON/JSONL exporters).
//!
//! # Layers
//!
//! ```text
//! runcollect: infra ──> runcollect-core: app ──> domain
//! ```
//!
//! `runcollect-core` holds the pure [`domain`] model and the [`app`] use cases
//! with port traits; `runcollect` re-exports both, implements the ports in
//! [`infra`], and provides the CLI binary behind the `cli` feature.
//!
//! # Command line
//!
//! The argument parser in `src/main.rs` is the source of truth for flags and
//! help text. Typical workflow:
//!
//! ```text
//! runcollect collect --repo <path> [--repo-name <owner/name>] [--ledger <jsonl>] [--prices <json>] --out <dir> [--fallback-window-secs <secs>] [--rework-window-days <days>] [--rework-by-file-overlap] [--gh-ci]
//! runcollect export --in <dir> [--out <file>]
//! runcollect snapshot --in <dir> --allow-repo <repo>... [--events <jsonl>] --out <public.json>
//! runcollect event add --events <jsonl> --kind <model|jig|process> --title <text> --repo <name> [--at <unix-secs>]
//! runcollect doctor --in <dir>
//! ```
//!
//! - **Output**: machine-readable data (JSON / JSONL) is written to the
//!   configured `--out` path or stdout; diagnostics and errors are written to
//!   stderr.
//! - **Exit codes**: `0` on success; non-zero on invalid arguments, I/O
//!   failures, or when `snapshot` detects a leak pattern and aborts
//!   (fail-closed).
//!
//! # Security
//!
//! - **Trust boundary**: local ledger files, repository metadata, and paths
//!   read during collection may contain private information and are treated as
//!   sensitive input.
//! - **Fail-closed public export**: `PublicSnapshot` structurally excludes
//!   free-form text (prompts, diffs, commit bodies), local paths, credentials,
//!   and personal identifiers. Before writing the snapshot JSON, a static
//!   check scans the serialized output for home directory paths, secret
//!   patterns, and non-public repository names and aborts without writing if
//!   any match is found.
//! - **Environment**: credentials or configuration required by Git/GitHub
//!   adapters are read only in [`infra`] and are never serialized into outputs.
//!
//! # Compatibility
//!
//! `runcollect` follows Semantic Versioning. Prior to `1.0.0`, minor versions
//! (`0.x.0`) may introduce breaking changes to the library API, CLI options,
//! or snapshot schema; patch versions preserve compatibility.
//!
//! # Limitations
//!
//! - Does not compute token accounting or cost ledgers (delegated to
//!   `tokenprobe`).
//! - Does not perform statistical estimation, control charts, or group
//!   comparisons (delegated to `runchart`).
//! - Does not define heuristic quality scores; judgements reflect primary
//!   sources (CI, reviews, post-merge rework).
//! - Does not execute or orchestrate coding agents.
#![warn(missing_docs)]

pub mod infra;

pub use runcollect_core::*;
