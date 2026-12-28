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
//! - `Placement`: where a ledger row went: one `WorkUnit`, matched by a mark of
//!   the row or by time, or none, with the repositories the row names.
//! - `JudgementFact`: primary-source quality observations for a `WorkUnit`
//!   (CI result, review rounds, and post-merge rework). One that was not
//!   observed is absent, not good.
//! - Settled: the rework window of a merged `WorkUnit` had ended when it was
//!   collected, so "no rework" is an answer.
//! - Unpriced: a row that has no cost, since none is written in it and no price
//!   gives one. A cost of `0` is a cost.
//! - Bundle: everything one `collect` gave, over all its repositories. A
//!   `RepoView` is what is shown of one of them.
//! - `ProcessEvent`: a timestamped record of a workflow, model, or tooling
//!   change used as a split point in time-series analysis.
//! - `PublicSnapshot`: an allowlist-only JSON payload combining work-unit
//!   summaries and `runchart` statistics for public dashboards.
//!
//! # Map
//!
//! - [`domain`]: pure types, attribution rules, rework detection rules, and
//!   public-snapshot allowlist rules (re-exported from `runcollect-core`).
//! - [`work`] and [`price`]: the work units that a history and its CI runs give,
//!   and the cost of a call (re-exported from `runcollect-core`).
//! - [`app`]: use cases and external port traits (re-exported from
//!   `runcollect-core`).
//! - [`infra`]: I/O adapters implementing the ports (`tokenprobe` JSONL,
//!   Git/GitHub metadata, event store, and JSON/JSONL exporters).
//!
//! # Layers
//!
//! ```text
//! runcollect: infra ──┬─> runcollect-core: app ────────────┬──> domain
//!                     └─> runcollect-core: work, price ────┘
//! ```
//!
//! `runcollect-core` holds the pure model ([`domain`], [`work`], [`price`]) and
//! the [`app`] use cases with port traits; `runcollect` re-exports both, implements the ports in
//! [`infra`], and provides the CLI binary behind the `cli` feature.
//!
//! # Ledger input
//!
//! `collect` reads `tokenprobe rows` output of `version` 1 and needs its `end`
//! line. The tags of a row are tried as `#commit:<hash>` first, then as
//! `#issue:<n>` or `#pr:<n>`, which need a `#repo:<owner/name>` tag on the same
//! row. A row that no mark places is placed by time, among the work of the
//! repositories its `#repo` tags name. A row with no `#repo` tag is not placed
//! by time: it can be for work that is not collected. For a ledger that holds
//! the calls of one repository only, `--untagged-by-time` has such rows placed
//! by time. [`infra::JsonlTokenSource`] states the full rules.
//!
//! Several ledgers can be given; the same call twice, in one or over several,
//! is an error. What gives a row its cost is in [`infra::token_source`], and
//! the shape of the price table in [`infra::parse_price_table`]. A price holds
//! for the model it is of, with or without a date at its end, and for no other
//! model whose name begins the same.
//!
//! # Several repositories
//!
//! `collect --repos <file>` reads the work of every repository of the list
//! ([`infra::read_repo_list`]) and gives each row at most one work unit over all
//! of them. Collecting each repository on its own with the same ledger could
//! give one call to two.
//!
//! `export` and `snapshot` then take one repository out of the bundle. They see
//! the rows of its work units and the unplaced rows that name it and no other,
//! and nothing else: not even a count says that there are other rows.
//! `doctor` without `--repo-name` is over the whole bundle, where every row
//! counts once.
//!
//! # Rounding
//!
//! A cost is rounded **once per row, when the ledger is read**, to a whole
//! micro-USD (a millionth of a USD), with a half going up. Every sum after that
//! is of whole numbers and rounds nothing, so the cost of the allocated and of
//! the unallocated rows always make up the cost of all.
//!
//! | Where | What | How | Error |
//! |---|---|---|---|
//! | a row priced by its tokens ([`price::ModelPrice::estimate_cost_micros`]) | tokens × price, over all kinds of tokens | added up first, then rounded once; not per kind | at most 0.5 micro a row |
//! | a row with `cost_usd` or `reported_cost` | USD × 1,000,000 | rounded once | at most 0.5 micro a row; none for an amount with no digit below a micro |
//! | a row with `cost_micros` | the number as it is | not rounded | none |
//! | the total of a unit, an account, a model or a repository | the sum of its rows | not rounded | that of its rows: at most 0.5 micro × rows |
//! | `cost` in the `runchart` records | micro-USD ÷ 1,000,000 | not rounded | that of a floating-point number |
//! | `unallocated_token_bps` of `doctor` | unallocated ÷ all tokens | down to a whole basis point | less than 1 basis point |
//!
//! Prices are binary floating-point numbers. A row whose amount looks like
//! exactly a half can therefore go either way, within 1 micro.
//!
//! # Snapshot
//!
//! The snapshot JSON has `"v": 2`. A value that is absent is `null`, and its
//! field is there. [`infra::PublicSnapshotDto`] has the fields. To read it:
//!
//! - The CI pass rate is `first_pass_count / ci_observed_count`, and the rework
//!   rate `rework_count / rework_observed_count`. Units with no answer are in
//!   neither number.
//! - A `trials` entry can have `had_rework: true` with `rework_settled: false`.
//!   It is counted once its window has ended.
//! - The cost of a total is of the rows that have one; `unpriced_rows` says how
//!   many have none. The average cost of a call is the cost divided by
//!   `row_count - unpriced_rows`.
//! - The cost of a `trials` entry is `null` when any of its rows has none, or it
//!   has no row.
//!
//! # Management accounting
//!
//! Beside `collect`, which gives each row to a work unit, two commands keep facts
//! and draw up accounts from them:
//!
//! ```text
//! git, gh, ledgers ──intake──> facts.jsonl ──┐
//! items.json (what counts, registered) ──────┴──accounts──> object × account × state
//! ```
//!
//! - `intake` asks the outside and adds what is new to the file
//!   ([`infra::fact_store`], [`infra::fact_source`]). Asking twice adds nothing.
//! - `accounts` reads that file alone. The same facts, items and time give
//!   the same accounts ([`accounts`]).
//! - What an object, an outcome and a measure are is in the items file
//!   ([`infra::item_file`]), not in the code. Objects are pull requests so far.
//! - `accounts --records` also writes one trial for each object that counted as an
//!   outcome, for `runchart` ([`infra::sample_view`]). Rates, intervals and
//!   comparisons are its part.
//! - What a call cost is on the lines its ledger gives (`costs` of `tokenprobe`),
//!   each on a ground of its own. A valuation item says which one is read, and
//!   nothing here works out a price.
//! - The ties `worktree` and `branch` go by the name a call was made in: a
//!   worktree is that of the branch that ends with its name after the last `/`. A
//!   name leads to a pull request until that has ended, and from when the last one
//!   ended that had it before. Give `worktree` first: a session can go on naming
//!   the branch it was on before.
//! - The tie `next_commit` holds only for sessions whose commits are all
//!   recorded: where some are missing, calls go to a later one that is not theirs.
//!
//! # Command line
//!
//! The argument parser in `src/main.rs` is the source of truth for flags and
//! help text. Typical workflow:
//!
//! ```text
//! runcollect collect --repo <path> [--repo-name <owner/name>] [--ledger <jsonl>]... [--prices <json>] --out <dir> [--fallback-window-secs <secs>] [--rework-window-days <days>] [--rework-by-file-overlap] [--gh-ci] [--untagged-by-time]
//! runcollect collect --repos <repos.json> [--ledger <jsonl>]... [--prices <json>] --out <dir>
//! runcollect export --in <dir> [--repo-name <name>] [--out <file>]
//! runcollect snapshot --in <dir> [--repo-name <name>] --allow-repo <repo>... [--events <jsonl>] --out <public.json>
//! runcollect event add --events <jsonl> --kind <model|jig|process> --title <text> --repo <name> [--at <unix-secs>]
//! runcollect doctor --in <dir> [--repo-name <name>]
//! ```
//!
//! For example, two repositories and one ledger:
//!
//! ```text
//! $ cat repos.json
//! [{"repo": "acme/demo", "path": "../demo", "gh_ci": true},
//!  {"repo": "acme/tools", "path": "../tools"}]
//! $ runcollect collect --repos repos.json --ledger rows.jsonl --prices prices.json --out out
//! $ runcollect doctor --in out
//! $ runcollect snapshot --in out --repo-name acme/demo --allow-repo acme/demo --out demo.json
//! ```
//!
//! - **One or several**: exactly one of `--repo` and `--repos` is needed. The
//!   settings of a repository are options with `--repo`, and fields of the list
//!   with `--repos`; the options are then an error.
//! - **Choosing a repository**: `--repo-name` of `export` and `snapshot` can be
//!   left out when the bundle has one repository. `doctor` without it reports on
//!   the whole bundle.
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
//!   check scans the serialized output for home directory paths and secret
//!   patterns, and aborts without writing if any match is found. It also aborts
//!   when the repository of the snapshot is not public, that is, not given with
//!   `--allow-repo`; upper and lower case do not matter. It does not look for the
//!   names of other repositories in the text, such as in the title of an event.
//! - **Environment**: credentials or configuration required by Git/GitHub
//!   adapters are read only in [`infra`] and are never serialized into outputs.
//!
//! # Compatibility
//!
//! `runcollect` follows Semantic Versioning. Prior to `1.0.0`, minor versions
//! (`0.x.0`) may introduce breaking changes to the library API, CLI options,
//! or snapshot schema; patch versions preserve compatibility.
//!
//! The snapshot, the bundle and the `runchart` records each say their version
//! in `v`. A bundle is read only by the version that wrote it: run `collect`
//! again.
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
//! - A commit removed by a squash, an amend or a rebase is in no work unit, so
//!   a `#commit:<hash>` tag naming it matches none.
//! - A work unit is numbered by the first `#<n>` in the commit subject, an issue
//!   or a pull request. The tag of the other one does not match it.
//! - A row whose marks match no work unit is attributed by time only among the
//!   work of the repositories it names. One that names none stays unallocated;
//!   with `--untagged-by-time` it is attributed by time too, and calls made for
//!   another repository can be included.
//! - `ci_first_pass` is the newest result of each workflow. Whether an earlier
//!   run of the same commit failed is not seen, in spite of the name.
//! - Only the newest workflow runs are read (`gh run list`, with the limit in
//!   [`infra::git_source`]). Older commits have no CI result.
//! - A row whose `tokens` are absent counts as 0 tokens. It is not priced.
//! - A row that marks several work units goes to one of them, chosen by when
//!   each ended: an approximation.
//! - A repository with no `origin` is named after its directory, which a
//!   `#repo:<owner/name>` tag does not match. Give the name with `--repo-name`.
//! - How sure the source of a tag was (`from[].strength`) is not read: a tag of
//!   any strength is taken as surer than the time.
//! - A tag whose value is not a hash or a number, such as `#commit:HEAD` or
//!   `#issue:abc`, is not used.
//! - `#commit` is narrowed by `#repo` only when it matches several repositories,
//!   so a short hash of a repository that is not collected can by chance match a
//!   commit of one that is.
#![warn(missing_docs)]

pub mod infra;

pub use runcollect_core::*;
