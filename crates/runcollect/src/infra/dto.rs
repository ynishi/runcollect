//! Serde DTOs and JSON persistence helpers for `infra` adapters.
//!
//! Keeps `runcollect-core` free of serialization dependencies by translating
//! between core domain structs and serde-annotated exchange payloads at the
//! `infra` boundary.
//!
//! ```text
//! CollectedFacts <──> bundle.json (v 2)
//! PublicSnapshot ───> snapshot JSON (v 2)
//! RunchartExport ─┬─> runchart JSON Lines (v 1)
//!                 └─> runchart JSON payload (v 2)
//! ```
//!
//! What is absent is written as `null` in the bundle and in the snapshot, so a
//! reader can tell it from `0` and from an unknown version. In the `runchart`
//! records it is not written at all: `runchart` counts a missing value or
//! judgement as missing.
//!
//! # Errors
//!
//! [`InfraError::BundleVersion`]: the bundle was written by another version of
//! `runcollect`. Run `collect` again; a bundle is an intermediate file and is
//! not converted.
//!
//! [`InfraError::App`] from [`read_bundle`]: the parts of the bundle do not fit
//! together ([`new_collected_facts`] says how they must), as in one that was
//! edited. Run `collect` again.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use runcollect_core::app::{AppError, RunchartExport};
use runcollect_core::domain::{
    AccountSummary, AttributedRow, AttributionLedger, CollectedFacts, DoctorReport, DomainError,
    JudgementFact, MatchedBy, ModelSummary, OverallReport, Placement, ProcessEvent,
    ProcessEventKind, PublicEventSummary, PublicSnapshot, PublicTrialSummary, RepoName, RepoReport,
    ReviewRound, ReworkFact, RowTotals, RunchartJudgement, RunchartLens, RunchartTrial, WorkUnit,
    WorkUnitId, new_collected_facts, new_process_event, new_repo_name, new_work_unit_id,
};
use serde::{Deserialize, Serialize};

/// Default filename for the collected bundle inside an output directory.
pub const BUNDLE_FILE_NAME: &str = "bundle.json";

/// Schema version of the collected bundle.
pub const BUNDLE_VERSION: u32 = 2;

/// Schema version of the public snapshot JSON.
pub const SNAPSHOT_VERSION: u32 = 2;

/// Schema version of the `runchart` JSON Lines ([`format_runchart_jsonl`]), which
/// `runchart` defines.
pub const RUNCHART_EXPORT_VERSION: u32 = 1;

/// Schema version of the `runchart` JSON payload ([`format_runchart_json`]). It is
/// 2 since each judgement is one lens and what is absent is not written.
pub const RUNCHART_PAYLOAD_VERSION: u32 = 2;

/// Errors returned by `infra` file persistence and serialization helpers.
#[derive(Debug)]
pub enum InfraError {
    /// Filesystem I/O failed.
    Io(std::io::Error),
    /// JSON serialization or deserialization failed.
    Json(serde_json::Error),
    /// The bundle has no version, or another one than [`BUNDLE_VERSION`].
    BundleVersion {
        /// The version found, as JSON, if any.
        found: Option<String>,
    },
    /// A core domain or application invariant failed.
    App(AppError),
}

impl fmt::Display for InfraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InfraError::Io(err) => write!(f, "I/O error: {err}"),
            InfraError::Json(err) => write!(f, "JSON error: {err}"),
            InfraError::BundleVersion { found } => {
                match found {
                    Some(found) => write!(f, "the bundle has version {found}")?,
                    None => write!(f, "the bundle has no version")?,
                }
                write!(
                    f,
                    ", expected {BUNDLE_VERSION}: run `runcollect collect` again"
                )
            }
            InfraError::App(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for InfraError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            InfraError::Io(err) => Some(err),
            InfraError::Json(err) => Some(err),
            InfraError::BundleVersion { .. } => None,
            InfraError::App(err) => Some(err),
        }
    }
}

impl From<std::io::Error> for InfraError {
    fn from(err: std::io::Error) -> Self {
        InfraError::Io(err)
    }
}

impl From<serde_json::Error> for InfraError {
    fn from(err: serde_json::Error) -> Self {
        InfraError::Json(err)
    }
}

impl From<AppError> for InfraError {
    fn from(err: AppError) -> Self {
        InfraError::App(err)
    }
}

impl From<DomainError> for InfraError {
    fn from(err: DomainError) -> Self {
        InfraError::App(AppError::Domain(err))
    }
}

/// The version of a bundle, read before anything else of it.
#[derive(Debug, Deserialize)]
struct BundleVersionDto {
    v: Option<serde_json::Value>,
}

/// The bundle: [`CollectedFacts`] as `collect` writes it for `export`,
/// `snapshot` and `doctor`. It holds no totals.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CollectedBundleDto {
    v: u32,
    collected_at: u64,
    prices_version: Option<String>,
    repos: Vec<String>,
    untagged_by_time: bool,
    work_units: Vec<WorkUnitDto>,
    rows: Vec<AttributedRowDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkUnitIdDto {
    repo: String,
    key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReviewRoundDto {
    round: u32,
    findings: u32,
    fixed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReworkFactDto {
    rework_at: u64,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JudgementFactDto {
    ci_first_pass: Option<bool>,
    review_rounds: Vec<ReviewRoundDto>,
    rework: Option<ReworkFactDto>,
    rework_settled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkUnitDto {
    id: WorkUnitIdDto,
    commits: Vec<String>,
    started_at: u64,
    merged_at: Option<u64>,
    judgement: JudgementFactDto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MatchedByDto {
    Mark,
    Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlacementDto {
    Unit {
        repo: String,
        key: String,
        by: MatchedByDto,
    },
    Unplaced {
        repos: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AttributedRowDto {
    call_id: String,
    account: String,
    model: String,
    tokens: u64,
    cost_micros: Option<u64>,
    placement: PlacementDto,
    timestamp: u64,
}

/// Serde representation of [`RowTotals`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowTotalsDto {
    /// Number of rows.
    pub row_count: u64,
    /// Number of rows with no cost.
    pub unpriced_rows: u64,
    /// Sum of tokens.
    pub tokens: u64,
    /// Sum of the costs (micro-USD) of the rows that have one, or `null` when
    /// no row has one.
    pub cost_micros: Option<u64>,
}

/// Serde representation of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReportDto {
    /// Total ledger rows processed.
    pub total_rows: u64,
    /// Number of rows attributed to a work unit.
    pub allocated_rows: u64,
    /// Number of rows that remained unallocated.
    pub unallocated_rows: u64,
    /// Total tokens across all rows.
    pub total_tokens: u64,
    /// Tokens attributed to work units.
    pub allocated_tokens: u64,
    /// Tokens left unallocated.
    pub unallocated_tokens: u64,
    /// Unallocated token share in basis points (`0..=10_000`).
    pub unallocated_token_bps: u64,
    /// Total cost in micro-USD across the rows that have one.
    pub total_cost_micros: Option<u64>,
    /// Cost in micro-USD attributed to work units.
    pub allocated_cost_micros: Option<u64>,
    /// Cost in micro-USD left unallocated.
    pub unallocated_cost_micros: Option<u64>,
    /// Number of rows with no cost.
    pub total_unpriced_rows: u64,
    /// Number of rows attributed to a work unit that have no cost.
    pub allocated_unpriced_rows: u64,
    /// Number of unallocated rows with no cost.
    pub unallocated_unpriced_rows: u64,
}

/// Serde representation of [`RepoReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoReportDto {
    /// The repository.
    pub repo: String,
    /// The report of the rows shown for it.
    #[serde(flatten)]
    pub report: DoctorReportDto,
}

/// The rows of an [`OverallReport`] that are shown for no repository, by why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotShownDto {
    /// They name no repository.
    pub names_none: RowTotalsDto,
    /// They name several repositories.
    pub names_several: RowTotalsDto,
    /// The one repository they name was not collected.
    pub names_uncollected: RowTotalsDto,
}

/// Serde representation of [`OverallReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverallReportDto {
    /// The report of every row.
    pub overall: DoctorReportDto,
    /// The report of each collected repository.
    pub repos: Vec<RepoReportDto>,
    /// The rows shown for no repository.
    pub not_shown: NotShownDto,
}

/// Serde representation of [`ProcessEventKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessEventKindDto {
    /// Change of underlying LLM or model version.
    ModelChange,
    /// Change of harness, tooling, or jig configuration.
    JigChange,
    /// Change of engineering workflow or review process.
    ProcessChange,
}

/// Serde representation of [`ProcessEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEventDto {
    /// Unique event identifier.
    pub id: String,
    /// Unix timestamp (seconds) when the change took effect.
    pub timestamp: u64,
    /// Category of the process event.
    pub kind: ProcessEventKindDto,
    /// Short non-empty title describing the change.
    pub title: String,
    /// Repository slug to which this event applies.
    pub repo: String,
}

/// Serde representation of [`AccountSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummaryDto {
    /// Account label that incurred the usage.
    pub account: String,
    /// The totals of its rows.
    #[serde(flatten)]
    pub totals: RowTotalsDto,
}

/// Serde representation of [`ModelSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSummaryDto {
    /// Model identifier used for the calls.
    pub model: String,
    /// The totals of its rows.
    #[serde(flatten)]
    pub totals: RowTotalsDto,
}

/// Serde representation of [`PublicEventSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicEventSummaryDto {
    /// Unix timestamp (seconds) when the change took effect.
    pub timestamp: u64,
    /// Category of the process event.
    pub kind: ProcessEventKindDto,
    /// Short non-empty title describing the change.
    pub title: String,
}

/// Serde representation of [`PublicTrialSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicTrialSummaryDto {
    /// Work-unit key.
    pub work_unit_key: String,
    /// Unix timestamp (seconds) when the work unit was merged; `null` when it
    /// is not merged.
    pub merged_at: Option<u64>,
    /// Elapsed lead time in seconds; `null` when it is not merged.
    pub lead_time_secs: Option<u64>,
    /// Whether CI passed; `null` when no CI result was observed.
    pub ci_first_pass: Option<bool>,
    /// Whether post-merge rework was found so far.
    pub had_rework: bool,
    /// Whether the rework window had ended.
    pub rework_settled: bool,
    /// Number of rows attributed to this work unit.
    pub row_count: u64,
    /// Number of those rows with no cost.
    pub unpriced_rows: u64,
    /// Total tokens attributed to this work unit.
    pub allocated_tokens: u64,
    /// Total cost (micro-USD) attributed to this work unit; `null` when it has
    /// no row or a row with no cost.
    pub allocated_cost_micros: Option<u64>,
}

/// Serde representation of [`PublicSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSnapshotDto {
    /// Schema version ([`SNAPSHOT_VERSION`]).
    pub v: u32,
    /// Public repository identifier.
    pub repo: String,
    /// Unix timestamp (seconds) when the snapshot was generated.
    pub generated_at: u64,
    /// Version of the price table given to `collect`; `null` when it has none.
    pub prices_version: Option<String>,
    /// Total number of work units summarized.
    pub work_unit_count: u64,
    /// Number of work units with an observed CI result.
    pub ci_observed_count: u64,
    /// Of `ci_observed_count`, the units whose CI passed.
    pub first_pass_count: u64,
    /// Number of work units whose rework window had ended.
    pub rework_observed_count: u64,
    /// Of `rework_observed_count`, the units with post-merge rework.
    pub rework_count: u64,
    /// Number of rows attributed to work units.
    pub allocated_row_count: u64,
    /// Number of those rows with no cost.
    pub allocated_unpriced_rows: u64,
    /// Total tokens attributed to work units.
    pub allocated_tokens: u64,
    /// Cost (micro-USD) of the rows attributed to work units that have one;
    /// `null` when none has.
    pub allocated_cost_micros: Option<u64>,
    /// Number of rows left unallocated.
    pub unallocated_row_count: u64,
    /// Number of those rows with no cost.
    pub unallocated_unpriced_rows: u64,
    /// Total tokens left unallocated.
    pub unallocated_tokens: u64,
    /// Cost (micro-USD) of the unallocated rows that have one; `null` when none
    /// has.
    pub unallocated_cost_micros: Option<u64>,
    /// Number of process events included in the timeline.
    pub event_count: u64,
    /// Per-account token and cost totals sorted by account name ascending.
    pub by_account: Vec<AccountSummaryDto>,
    /// Per-model token and cost totals sorted by model name ascending.
    pub by_model: Vec<ModelSummaryDto>,
    /// Public summaries of process events in timeline order.
    pub events: Vec<PublicEventSummaryDto>,
    /// Public summaries of individual work-unit trials.
    pub trials: Vec<PublicTrialSummaryDto>,
}

/// Serde representation of [`RunchartTrial`]. An absent value is not written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunchartTrialDto {
    /// Repository slug.
    pub repo: String,
    /// Work-unit key.
    pub work_unit_key: String,
    /// Unix timestamp (seconds) when work started.
    pub started_at: u64,
    /// Unix timestamp (seconds) when work merged, if merged.
    pub merged_at: Option<u64>,
    /// Elapsed lead time in seconds, if merged.
    pub lead_time_secs: Option<u64>,
    /// Total tokens attributed to this work unit, if it has a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_tokens: Option<u64>,
    /// Total cost (micro-USD) attributed to this work unit, if it has a row and
    /// all its rows have a cost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_cost_micros: Option<u64>,
}

/// Serde representation of [`RunchartJudgement`]: one lens of one work unit,
/// with only the fields of that lens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunchartJudgementDto {
    /// Repository slug.
    pub repo: String,
    /// Work-unit key.
    pub work_unit_key: String,
    /// Whether CI passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_first_pass: Option<bool>,
    /// Number of review rounds recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_round_count: Option<u32>,
    /// Total review findings across all rounds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_findings: Option<u32>,
    /// Whether post-merge rework was found in the whole window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub had_rework: Option<bool>,
}

/// Versioned `runchart` JSON exchange payload (`{"v": 2, "trials": [...], "judgements": [...]}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunchartExportPayload {
    /// Schema version ([`RUNCHART_PAYLOAD_VERSION`]).
    pub v: u32,
    /// Normalized trials for `runchart`.
    pub trials: Vec<RunchartTrialDto>,
    /// Primary-source judgements for `runchart`.
    pub judgements: Vec<RunchartJudgementDto>,
}

impl RunchartExportPayload {
    /// Convert a [`RunchartExport`] into a versioned serde payload.
    pub fn from_export(export: &RunchartExport) -> Self {
        Self {
            v: RUNCHART_PAYLOAD_VERSION,
            trials: export.trials.iter().map(RunchartTrialDto::from).collect(),
            judgements: export
                .judgements
                .iter()
                .map(RunchartJudgementDto::from)
                .collect(),
        }
    }
}

fn names_to_strings(repos: &[RepoName]) -> Vec<String> {
    repos.iter().map(ToString::to_string).collect()
}

fn strings_to_names(repos: &[String]) -> Result<Vec<RepoName>, DomainError> {
    repos.iter().map(|repo| new_repo_name(repo)).collect()
}

impl From<&WorkUnitId> for WorkUnitIdDto {
    fn from(v: &WorkUnitId) -> Self {
        Self {
            repo: v.repo.to_string(),
            key: v.key.clone(),
        }
    }
}

impl TryFrom<WorkUnitIdDto> for WorkUnitId {
    type Error = DomainError;

    fn try_from(v: WorkUnitIdDto) -> Result<Self, DomainError> {
        new_work_unit_id(new_repo_name(&v.repo)?, v.key)
    }
}

impl From<&ReviewRound> for ReviewRoundDto {
    fn from(v: &ReviewRound) -> Self {
        Self {
            round: v.round,
            findings: v.findings,
            fixed: v.fixed,
        }
    }
}

impl From<ReviewRoundDto> for ReviewRound {
    fn from(v: ReviewRoundDto) -> Self {
        Self {
            round: v.round,
            findings: v.findings,
            fixed: v.fixed,
        }
    }
}

impl From<&ReworkFact> for ReworkFactDto {
    fn from(v: &ReworkFact) -> Self {
        Self {
            rework_at: v.rework_at,
            reason: v.reason.clone(),
        }
    }
}

impl From<ReworkFactDto> for ReworkFact {
    fn from(v: ReworkFactDto) -> Self {
        Self {
            rework_at: v.rework_at,
            reason: v.reason,
        }
    }
}

impl From<&JudgementFact> for JudgementFactDto {
    fn from(v: &JudgementFact) -> Self {
        Self {
            ci_first_pass: v.ci_first_pass,
            review_rounds: v.review_rounds.iter().map(ReviewRoundDto::from).collect(),
            rework: v.rework.as_ref().map(ReworkFactDto::from),
            rework_settled: v.rework_settled,
        }
    }
}

impl From<JudgementFactDto> for JudgementFact {
    fn from(v: JudgementFactDto) -> Self {
        Self {
            ci_first_pass: v.ci_first_pass,
            review_rounds: v.review_rounds.into_iter().map(ReviewRound::from).collect(),
            rework: v.rework.map(ReworkFact::from),
            rework_settled: v.rework_settled,
        }
    }
}

impl From<&WorkUnit> for WorkUnitDto {
    fn from(v: &WorkUnit) -> Self {
        Self {
            id: WorkUnitIdDto::from(&v.id),
            commits: v.commits.clone(),
            started_at: v.started_at,
            merged_at: v.merged_at,
            judgement: JudgementFactDto::from(&v.judgement),
        }
    }
}

impl TryFrom<WorkUnitDto> for WorkUnit {
    type Error = DomainError;

    fn try_from(v: WorkUnitDto) -> Result<Self, DomainError> {
        Ok(Self {
            id: WorkUnitId::try_from(v.id)?,
            commits: v.commits,
            started_at: v.started_at,
            merged_at: v.merged_at,
            judgement: JudgementFact::from(v.judgement),
        })
    }
}

impl From<MatchedBy> for MatchedByDto {
    fn from(v: MatchedBy) -> Self {
        match v {
            MatchedBy::Mark => MatchedByDto::Mark,
            MatchedBy::Time => MatchedByDto::Time,
        }
    }
}

impl From<MatchedByDto> for MatchedBy {
    fn from(v: MatchedByDto) -> Self {
        match v {
            MatchedByDto::Mark => MatchedBy::Mark,
            MatchedByDto::Time => MatchedBy::Time,
        }
    }
}

impl From<&Placement> for PlacementDto {
    fn from(v: &Placement) -> Self {
        match v {
            Placement::Unit { unit, by } => PlacementDto::Unit {
                repo: unit.repo.to_string(),
                key: unit.key.clone(),
                by: MatchedByDto::from(*by),
            },
            Placement::Unplaced { repos } => PlacementDto::Unplaced {
                repos: names_to_strings(repos),
            },
        }
    }
}

impl TryFrom<PlacementDto> for Placement {
    type Error = DomainError;

    fn try_from(v: PlacementDto) -> Result<Self, DomainError> {
        Ok(match v {
            PlacementDto::Unit { repo, key, by } => Placement::Unit {
                unit: new_work_unit_id(new_repo_name(&repo)?, key)?,
                by: MatchedBy::from(by),
            },
            PlacementDto::Unplaced { repos } => Placement::Unplaced {
                repos: strings_to_names(&repos)?,
            },
        })
    }
}

impl From<&AttributedRow> for AttributedRowDto {
    fn from(v: &AttributedRow) -> Self {
        Self {
            call_id: v.call_id.clone(),
            account: v.account.clone(),
            model: v.model.clone(),
            tokens: v.tokens,
            cost_micros: v.cost_micros,
            placement: PlacementDto::from(&v.placement),
            timestamp: v.timestamp,
        }
    }
}

impl TryFrom<AttributedRowDto> for AttributedRow {
    type Error = DomainError;

    fn try_from(v: AttributedRowDto) -> Result<Self, DomainError> {
        Ok(Self {
            call_id: v.call_id,
            account: v.account,
            model: v.model,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
            placement: Placement::try_from(v.placement)?,
            timestamp: v.timestamp,
        })
    }
}

impl From<&CollectedFacts> for CollectedBundleDto {
    fn from(v: &CollectedFacts) -> Self {
        Self {
            v: BUNDLE_VERSION,
            collected_at: v.collected_at(),
            prices_version: v.prices_version().map(ToString::to_string),
            repos: names_to_strings(v.repos()),
            untagged_by_time: v.untagged_by_time(),
            work_units: v.work_units().iter().map(WorkUnitDto::from).collect(),
            rows: v.ledger().rows.iter().map(AttributedRowDto::from).collect(),
        }
    }
}

impl TryFrom<CollectedBundleDto> for CollectedFacts {
    type Error = DomainError;

    fn try_from(v: CollectedBundleDto) -> Result<Self, DomainError> {
        new_collected_facts(
            v.collected_at,
            v.prices_version,
            strings_to_names(&v.repos)?,
            v.untagged_by_time,
            v.work_units
                .into_iter()
                .map(WorkUnit::try_from)
                .collect::<Result<_, _>>()?,
            AttributionLedger {
                rows: v
                    .rows
                    .into_iter()
                    .map(AttributedRow::try_from)
                    .collect::<Result<_, _>>()?,
            },
        )
    }
}

impl From<&RowTotals> for RowTotalsDto {
    fn from(v: &RowTotals) -> Self {
        Self {
            row_count: v.row_count,
            unpriced_rows: v.unpriced_rows,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
        }
    }
}

impl From<&DoctorReport> for DoctorReportDto {
    fn from(v: &DoctorReport) -> Self {
        Self {
            total_rows: v.total.row_count,
            allocated_rows: v.allocated.row_count,
            unallocated_rows: v.unallocated.row_count,
            total_tokens: v.total.tokens,
            allocated_tokens: v.allocated.tokens,
            unallocated_tokens: v.unallocated.tokens,
            unallocated_token_bps: v.unallocated_token_bps,
            total_cost_micros: v.total.cost_micros,
            allocated_cost_micros: v.allocated.cost_micros,
            unallocated_cost_micros: v.unallocated.cost_micros,
            total_unpriced_rows: v.total.unpriced_rows,
            allocated_unpriced_rows: v.allocated.unpriced_rows,
            unallocated_unpriced_rows: v.unallocated.unpriced_rows,
        }
    }
}

impl From<&RepoReport> for RepoReportDto {
    fn from(v: &RepoReport) -> Self {
        Self {
            repo: v.repo.to_string(),
            report: DoctorReportDto::from(&v.report),
        }
    }
}

impl From<&OverallReport> for OverallReportDto {
    fn from(v: &OverallReport) -> Self {
        Self {
            overall: DoctorReportDto::from(&v.overall),
            repos: v.repos.iter().map(RepoReportDto::from).collect(),
            not_shown: NotShownDto {
                names_none: RowTotalsDto::from(&v.names_none),
                names_several: RowTotalsDto::from(&v.names_several),
                names_uncollected: RowTotalsDto::from(&v.names_uncollected),
            },
        }
    }
}

impl From<&ProcessEventKind> for ProcessEventKindDto {
    fn from(v: &ProcessEventKind) -> Self {
        match v {
            ProcessEventKind::ModelChange => ProcessEventKindDto::ModelChange,
            ProcessEventKind::JigChange => ProcessEventKindDto::JigChange,
            ProcessEventKind::ProcessChange => ProcessEventKindDto::ProcessChange,
        }
    }
}

impl From<ProcessEventKindDto> for ProcessEventKind {
    fn from(v: ProcessEventKindDto) -> Self {
        match v {
            ProcessEventKindDto::ModelChange => ProcessEventKind::ModelChange,
            ProcessEventKindDto::JigChange => ProcessEventKind::JigChange,
            ProcessEventKindDto::ProcessChange => ProcessEventKind::ProcessChange,
        }
    }
}

impl From<&ProcessEvent> for ProcessEventDto {
    fn from(v: &ProcessEvent) -> Self {
        Self {
            id: v.id.clone(),
            timestamp: v.timestamp,
            kind: ProcessEventKindDto::from(&v.kind),
            title: v.title.clone(),
            repo: v.repo.to_string(),
        }
    }
}

impl TryFrom<ProcessEventDto> for ProcessEvent {
    type Error = DomainError;

    fn try_from(v: ProcessEventDto) -> Result<Self, DomainError> {
        let repo = new_repo_name(&v.repo)?;
        new_process_event(v.id, v.timestamp, v.kind.into(), v.title, repo)
    }
}

impl From<&AccountSummary> for AccountSummaryDto {
    fn from(v: &AccountSummary) -> Self {
        Self {
            account: v.account.clone(),
            totals: RowTotalsDto::from(&v.totals),
        }
    }
}

impl From<AccountSummary> for AccountSummaryDto {
    fn from(v: AccountSummary) -> Self {
        Self::from(&v)
    }
}

impl From<&ModelSummary> for ModelSummaryDto {
    fn from(v: &ModelSummary) -> Self {
        Self {
            model: v.model.clone(),
            totals: RowTotalsDto::from(&v.totals),
        }
    }
}

impl From<ModelSummary> for ModelSummaryDto {
    fn from(v: ModelSummary) -> Self {
        Self::from(&v)
    }
}

impl From<&PublicEventSummary> for PublicEventSummaryDto {
    fn from(v: &PublicEventSummary) -> Self {
        Self {
            timestamp: v.timestamp,
            kind: ProcessEventKindDto::from(&v.kind),
            title: v.title.clone(),
        }
    }
}

impl From<PublicEventSummary> for PublicEventSummaryDto {
    fn from(v: PublicEventSummary) -> Self {
        Self::from(&v)
    }
}

impl From<&PublicTrialSummary> for PublicTrialSummaryDto {
    fn from(v: &PublicTrialSummary) -> Self {
        Self {
            work_unit_key: v.work_unit_key.clone(),
            merged_at: v.merged_at,
            lead_time_secs: v.lead_time_secs,
            ci_first_pass: v.ci_first_pass,
            had_rework: v.had_rework,
            rework_settled: v.rework_settled,
            row_count: v.row_count,
            unpriced_rows: v.unpriced_rows,
            allocated_tokens: v.allocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
        }
    }
}

impl From<PublicTrialSummary> for PublicTrialSummaryDto {
    fn from(v: PublicTrialSummary) -> Self {
        Self::from(&v)
    }
}

impl From<&PublicSnapshot> for PublicSnapshotDto {
    fn from(v: &PublicSnapshot) -> Self {
        Self {
            v: SNAPSHOT_VERSION,
            repo: v.repo.to_string(),
            generated_at: v.generated_at,
            prices_version: v.prices_version.clone(),
            work_unit_count: v.work_unit_count,
            ci_observed_count: v.ci_observed_count,
            first_pass_count: v.first_pass_count,
            rework_observed_count: v.rework_observed_count,
            rework_count: v.rework_count,
            allocated_row_count: v.allocated.row_count,
            allocated_unpriced_rows: v.allocated.unpriced_rows,
            allocated_tokens: v.allocated.tokens,
            allocated_cost_micros: v.allocated.cost_micros,
            unallocated_row_count: v.unallocated.row_count,
            unallocated_unpriced_rows: v.unallocated.unpriced_rows,
            unallocated_tokens: v.unallocated.tokens,
            unallocated_cost_micros: v.unallocated.cost_micros,
            event_count: v.event_count,
            by_account: v.by_account.iter().map(AccountSummaryDto::from).collect(),
            by_model: v.by_model.iter().map(ModelSummaryDto::from).collect(),
            events: v.events.iter().map(PublicEventSummaryDto::from).collect(),
            trials: v.trials.iter().map(PublicTrialSummaryDto::from).collect(),
        }
    }
}

impl From<PublicSnapshot> for PublicSnapshotDto {
    fn from(v: PublicSnapshot) -> Self {
        Self::from(&v)
    }
}

impl From<&RunchartTrial> for RunchartTrialDto {
    fn from(v: &RunchartTrial) -> Self {
        Self {
            repo: v.repo.to_string(),
            work_unit_key: v.work_unit_key.clone(),
            started_at: v.started_at,
            merged_at: v.merged_at,
            lead_time_secs: v.lead_time_secs,
            allocated_tokens: v.allocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
        }
    }
}

impl From<&RunchartJudgement> for RunchartJudgementDto {
    fn from(v: &RunchartJudgement) -> Self {
        let mut dto = Self {
            repo: v.repo.to_string(),
            work_unit_key: v.work_unit_key.clone(),
            ci_first_pass: None,
            review_round_count: None,
            total_findings: None,
            had_rework: None,
        };
        match v.lens {
            RunchartLens::CiFirstPass { passed } => dto.ci_first_pass = Some(passed),
            RunchartLens::Reviews {
                round_count,
                total_findings,
            } => {
                dto.review_round_count = Some(round_count);
                dto.total_findings = Some(total_findings);
            }
            RunchartLens::NoRework { had_rework } => dto.had_rework = Some(had_rework),
        }
        dto
    }
}

/// Write [`CollectedFacts`] to `<dir>/bundle.json`.
pub fn write_bundle(dir: &Path, facts: &CollectedFacts) -> Result<PathBuf, InfraError> {
    fs::create_dir_all(dir)?;
    let path = dir.join(BUNDLE_FILE_NAME);
    let mut json = serde_json::to_string_pretty(&CollectedBundleDto::from(facts))?;
    json.push('\n');
    fs::write(&path, json)?;
    Ok(path)
}

/// Read [`CollectedFacts`] from `<dir>/bundle.json`. A bundle of another
/// version than [`BUNDLE_VERSION`], or of none, is an error.
pub fn read_bundle(dir: &Path) -> Result<CollectedFacts, InfraError> {
    let path = dir.join(BUNDLE_FILE_NAME);
    let content = fs::read_to_string(&path)?;
    let version: BundleVersionDto = serde_json::from_str(&content)?;
    if version.v.as_ref().and_then(serde_json::Value::as_u64) != Some(u64::from(BUNDLE_VERSION)) {
        return Err(InfraError::BundleVersion {
            found: version.v.map(|found| found.to_string()),
        });
    }
    let dto: CollectedBundleDto = serde_json::from_str(&content)?;
    Ok(CollectedFacts::try_from(dto)?)
}

/// Format a Unix timestamp in seconds as an RFC 3339 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`) using only the Rust standard library.
pub fn format_unix_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[derive(Debug, Serialize)]
struct RunchartTrialLine<'a> {
    v: u32,
    kind: &'static str,
    id: String,
    unit: &'a str,
    cell: &'static str,
    at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u64>,
}

#[derive(Debug, Serialize)]
struct RunchartJudgementLine<'a> {
    v: u32,
    kind: &'static str,
    lens: &'static str,
    unit: &'a str,
    verdict: &'static str,
    at: String,
}

/// Serialize a [`RunchartExport`] to `runchart` JSON Lines (`v = 1`),
/// emitting one `"trial"` line per work unit and one `"judgement"` line per
/// `ci_first_pass` and `no_rework` lens.
///
/// A trial with no cost has no `cost`, and one with no lead time no `duration`.
/// The review rounds have no line. `cost` is the whole micro-USD divided by a
/// million, not rounded.
pub fn format_runchart_jsonl(export: &RunchartExport) -> Result<String, InfraError> {
    let mut out = String::new();
    let mut at_by_unit: HashMap<&str, u64> = HashMap::with_capacity(export.trials.len());

    for trial in &export.trials {
        let ts = trial.merged_at.unwrap_or(trial.started_at);
        at_by_unit.insert(trial.work_unit_key.as_str(), ts);
        let line = RunchartTrialLine {
            v: RUNCHART_EXPORT_VERSION,
            kind: "trial",
            id: format!("t-{}", trial.work_unit_key),
            unit: trial.work_unit_key.as_str(),
            cell: "collect",
            at: format_unix_rfc3339(ts),
            cost: trial
                .allocated_cost_micros
                .map(|micros| micros as f64 / 1_000_000.0),
            duration: trial.lead_time_secs,
        };
        out.push_str(&serde_json::to_string(&line)?);
        out.push('\n');
    }

    for judgement in &export.judgements {
        let (lens, good) = match judgement.lens {
            RunchartLens::CiFirstPass { passed } => ("ci_first_pass", passed),
            RunchartLens::NoRework { had_rework } => ("no_rework", !had_rework),
            RunchartLens::Reviews { .. } => continue,
        };
        let ts = at_by_unit
            .get(judgement.work_unit_key.as_str())
            .copied()
            .unwrap_or(0);
        let line = RunchartJudgementLine {
            v: RUNCHART_EXPORT_VERSION,
            kind: "judgement",
            lens,
            unit: judgement.work_unit_key.as_str(),
            verdict: if good { "good" } else { "bad" },
            at: format_unix_rfc3339(ts),
        };
        out.push_str(&serde_json::to_string(&line)?);
        out.push('\n');
    }

    Ok(out)
}

fn to_pretty_json<T: Serialize>(dto: &T) -> Result<String, InfraError> {
    let mut json = serde_json::to_string_pretty(dto)?;
    json.push('\n');
    Ok(json)
}

/// Serialize a [`RunchartExport`] to pretty JSON with `"v": 2`.
pub fn format_runchart_json(export: &RunchartExport) -> Result<String, InfraError> {
    to_pretty_json(&RunchartExportPayload::from_export(export))
}

/// Serialize the [`DoctorReport`] of one repository to pretty JSON.
pub fn format_doctor_json(report: &DoctorReport) -> Result<String, InfraError> {
    to_pretty_json(&DoctorReportDto::from(report))
}

/// Serialize the [`OverallReport`] of a collection to pretty JSON.
pub fn format_overall_doctor_json(report: &OverallReport) -> Result<String, InfraError> {
    to_pretty_json(&OverallReportDto::from(report))
}

/// Serialize a [`ProcessEvent`] to pretty JSON.
pub fn format_event_json(event: &ProcessEvent) -> Result<String, InfraError> {
    to_pretty_json(&ProcessEventDto::from(event))
}
