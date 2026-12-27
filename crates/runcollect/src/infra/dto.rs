//! Serde DTOs and JSON persistence helpers for `infra` adapters.
//!
//! Keeps `runcollect-core` free of serialization dependencies by translating
//! between core domain structs and serde-annotated exchange payloads at the
//! `infra` boundary.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use runcollect_core::app::{AppError, RunchartExport};
use runcollect_core::domain::{
    AccountSummary, AttributedRow, AttributionLedger, AttributionMethod, DoctorReport,
    JudgementFact, ModelSummary, ProcessEvent, ProcessEventKind, PublicEventSummary,
    PublicSnapshot, PublicTrialSummary, ReviewRound, ReworkFact, RunchartJudgement, RunchartTrial,
    WorkUnit, WorkUnitId,
};
use serde::{Deserialize, Serialize};

/// Default filename for the collected bundle inside an output directory.
pub const BUNDLE_FILE_NAME: &str = "bundle.json";

/// Schema version of the `runchart` JSON export payload.
pub const RUNCHART_EXPORT_VERSION: u32 = 1;

/// Errors returned by `infra` file persistence and serialization helpers.
#[derive(Debug)]
pub enum InfraError {
    /// Filesystem I/O failed.
    Io(std::io::Error),
    /// JSON serialization or deserialization failed.
    Json(serde_json::Error),
    /// A core domain or application invariant failed.
    App(AppError),
}

impl fmt::Display for InfraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InfraError::Io(err) => write!(f, "I/O error: {err}"),
            InfraError::Json(err) => write!(f, "JSON error: {err}"),
            InfraError::App(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for InfraError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            InfraError::Io(err) => Some(err),
            InfraError::Json(err) => Some(err),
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

/// Intermediate artifact produced by `collect` and consumed by `export`,
/// `snapshot`, and `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedBundle {
    /// Target repository slug (e.g. `owner/repo`).
    pub repo: String,
    /// Normalized work units collected from Git history.
    pub work_units: Vec<WorkUnit>,
    /// Token attribution ledger conserving all input rows.
    pub ledger: AttributionLedger,
    /// Diagnostic summary computed from `ledger`.
    pub doctor: DoctorReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CollectedBundleDto {
    #[serde(default)]
    repo: String,
    work_units: Vec<WorkUnitDto>,
    ledger: AttributionLedgerDto,
    doctor: DoctorReportDto,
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
    ci_first_pass: bool,
    review_rounds: Vec<ReviewRoundDto>,
    rework: Option<ReworkFactDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkUnitDto {
    id: WorkUnitIdDto,
    commits: Vec<String>,
    started_at: u64,
    merged_at: Option<u64>,
    judgement: JudgementFactDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttributionMethodDto {
    ExplicitTag,
    TimeWindowFallback,
    Unallocated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AttributedRowDto {
    call_id: String,
    account: String,
    model: String,
    tokens: u64,
    cost_micros: u64,
    work_unit_key: Option<String>,
    method: AttributionMethodDto,
    timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AttributionLedgerDto {
    rows: Vec<AttributedRowDto>,
    allocated_tokens: u64,
    unallocated_tokens: u64,
    allocated_cost_micros: u64,
    unallocated_cost_micros: u64,
}

/// Serde representation of [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReportDto {
    /// Total ledger rows processed.
    pub total_rows: u64,
    /// Number of rows attributed via explicit tag or time-window fallback.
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
    /// Total cost in micro-USD across all rows.
    pub total_cost_micros: u64,
    /// Cost in micro-USD attributed to work units.
    pub allocated_cost_micros: u64,
    /// Cost in micro-USD left unallocated.
    pub unallocated_cost_micros: u64,
    /// Whether running ledger totals match row-level sums.
    pub conservation_ok: bool,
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
    /// Number of ledger rows attributed to this account.
    pub row_count: u64,
    /// Total tokens consumed by this account.
    pub tokens: u64,
    /// Total cost in micro-USD incurred by this account.
    pub cost_micros: u64,
}

/// Serde representation of [`ModelSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSummaryDto {
    /// Model identifier used for the calls.
    pub model: String,
    /// Number of ledger rows attributed to this model.
    pub row_count: u64,
    /// Total tokens consumed by this model.
    pub tokens: u64,
    /// Total cost in micro-USD incurred by this model.
    pub cost_micros: u64,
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
    /// Unix timestamp (seconds) when the work unit was merged, if merged.
    pub merged_at: Option<u64>,
    /// Elapsed lead time in seconds (`0` when unmerged).
    pub lead_time_secs: u64,
    /// Whether CI passed on the first attempt.
    pub ci_first_pass: bool,
    /// Whether post-merge rework was recorded.
    pub had_rework: bool,
    /// Total tokens attributed to this work unit.
    pub allocated_tokens: u64,
    /// Total cost (micro-USD) attributed to this work unit.
    pub allocated_cost_micros: u64,
}

/// Serde representation of [`PublicSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSnapshotDto {
    /// Public repository identifier.
    pub repo: String,
    /// Unix timestamp (seconds) when the snapshot was generated.
    pub generated_at: u64,
    /// Total number of work units summarized.
    pub work_unit_count: u64,
    /// Number of work units whose CI passed on the first attempt.
    pub first_pass_count: u64,
    /// Number of work units with recorded post-merge rework.
    pub rework_count: u64,
    /// Total tokens attributed to work units.
    pub allocated_tokens: u64,
    /// Total tokens left unallocated.
    pub unallocated_tokens: u64,
    /// Total cost (micro-USD) attributed to work units.
    pub allocated_cost_micros: u64,
    /// Total cost (micro-USD) left unallocated.
    pub unallocated_cost_micros: u64,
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

/// Serde representation of [`RunchartTrial`].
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
    /// Total tokens attributed to this work unit.
    pub allocated_tokens: u64,
    /// Total cost (micro-USD) attributed to this work unit.
    pub allocated_cost_micros: u64,
}

/// Serde representation of [`RunchartJudgement`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunchartJudgementDto {
    /// Repository slug.
    pub repo: String,
    /// Work-unit key.
    pub work_unit_key: String,
    /// Whether CI passed on the first attempt.
    pub ci_first_pass: bool,
    /// Number of review rounds recorded.
    pub review_round_count: u32,
    /// Total review findings across all rounds.
    pub total_findings: u32,
    /// Whether post-merge rework was recorded.
    pub had_rework: bool,
}

/// Versioned `runchart` JSON exchange payload (`{"v": 1, "trials": [...], "judgements": [...]}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunchartExportPayload {
    /// Schema version (always `1`).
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
            v: RUNCHART_EXPORT_VERSION,
            trials: export.trials.iter().map(RunchartTrialDto::from).collect(),
            judgements: export
                .judgements
                .iter()
                .map(RunchartJudgementDto::from)
                .collect(),
        }
    }
}

impl From<&WorkUnitId> for WorkUnitIdDto {
    fn from(v: &WorkUnitId) -> Self {
        Self {
            repo: v.repo.clone(),
            key: v.key.clone(),
        }
    }
}

impl From<WorkUnitIdDto> for WorkUnitId {
    fn from(v: WorkUnitIdDto) -> Self {
        Self {
            repo: v.repo,
            key: v.key,
        }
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
        }
    }
}

impl From<JudgementFactDto> for JudgementFact {
    fn from(v: JudgementFactDto) -> Self {
        Self {
            ci_first_pass: v.ci_first_pass,
            review_rounds: v.review_rounds.into_iter().map(ReviewRound::from).collect(),
            rework: v.rework.map(ReworkFact::from),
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

impl From<WorkUnitDto> for WorkUnit {
    fn from(v: WorkUnitDto) -> Self {
        Self {
            id: WorkUnitId::from(v.id),
            commits: v.commits,
            started_at: v.started_at,
            merged_at: v.merged_at,
            judgement: JudgementFact::from(v.judgement),
        }
    }
}

impl From<&AttributionMethod> for AttributionMethodDto {
    fn from(v: &AttributionMethod) -> Self {
        match v {
            AttributionMethod::ExplicitTag => AttributionMethodDto::ExplicitTag,
            AttributionMethod::TimeWindowFallback => AttributionMethodDto::TimeWindowFallback,
            AttributionMethod::Unallocated => AttributionMethodDto::Unallocated,
        }
    }
}

impl From<AttributionMethodDto> for AttributionMethod {
    fn from(v: AttributionMethodDto) -> Self {
        match v {
            AttributionMethodDto::ExplicitTag => AttributionMethod::ExplicitTag,
            AttributionMethodDto::TimeWindowFallback => AttributionMethod::TimeWindowFallback,
            AttributionMethodDto::Unallocated => AttributionMethod::Unallocated,
        }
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
            work_unit_key: v.work_unit_key.clone(),
            method: AttributionMethodDto::from(&v.method),
            timestamp: v.timestamp,
        }
    }
}

impl From<AttributedRowDto> for AttributedRow {
    fn from(v: AttributedRowDto) -> Self {
        Self {
            call_id: v.call_id,
            account: v.account,
            model: v.model,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
            work_unit_key: v.work_unit_key,
            method: AttributionMethod::from(v.method),
            timestamp: v.timestamp,
        }
    }
}

impl From<&AttributionLedger> for AttributionLedgerDto {
    fn from(v: &AttributionLedger) -> Self {
        Self {
            rows: v.rows.iter().map(AttributedRowDto::from).collect(),
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
        }
    }
}

impl From<AttributionLedgerDto> for AttributionLedger {
    fn from(v: AttributionLedgerDto) -> Self {
        Self {
            rows: v.rows.into_iter().map(AttributedRow::from).collect(),
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
        }
    }
}

impl From<&DoctorReport> for DoctorReportDto {
    fn from(v: &DoctorReport) -> Self {
        Self {
            total_rows: v.total_rows,
            allocated_rows: v.allocated_rows,
            unallocated_rows: v.unallocated_rows,
            total_tokens: v.total_tokens,
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            unallocated_token_bps: v.unallocated_token_bps,
            total_cost_micros: v.total_cost_micros,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
            conservation_ok: v.conservation_ok,
        }
    }
}

impl From<DoctorReportDto> for DoctorReport {
    fn from(v: DoctorReportDto) -> Self {
        Self {
            total_rows: v.total_rows,
            allocated_rows: v.allocated_rows,
            unallocated_rows: v.unallocated_rows,
            total_tokens: v.total_tokens,
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            unallocated_token_bps: v.unallocated_token_bps,
            total_cost_micros: v.total_cost_micros,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
            conservation_ok: v.conservation_ok,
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
            repo: v.repo.clone(),
        }
    }
}

impl From<ProcessEventDto> for ProcessEvent {
    fn from(v: ProcessEventDto) -> Self {
        Self {
            id: v.id,
            timestamp: v.timestamp,
            kind: ProcessEventKind::from(v.kind),
            title: v.title,
            repo: v.repo,
        }
    }
}

impl From<&AccountSummary> for AccountSummaryDto {
    fn from(v: &AccountSummary) -> Self {
        Self {
            account: v.account.clone(),
            row_count: v.row_count,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
        }
    }
}

impl From<AccountSummary> for AccountSummaryDto {
    fn from(v: AccountSummary) -> Self {
        Self {
            account: v.account,
            row_count: v.row_count,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
        }
    }
}

impl From<&ModelSummary> for ModelSummaryDto {
    fn from(v: &ModelSummary) -> Self {
        Self {
            model: v.model.clone(),
            row_count: v.row_count,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
        }
    }
}

impl From<ModelSummary> for ModelSummaryDto {
    fn from(v: ModelSummary) -> Self {
        Self {
            model: v.model,
            row_count: v.row_count,
            tokens: v.tokens,
            cost_micros: v.cost_micros,
        }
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
        Self {
            timestamp: v.timestamp,
            kind: ProcessEventKindDto::from(&v.kind),
            title: v.title,
        }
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
            allocated_tokens: v.allocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
        }
    }
}

impl From<PublicTrialSummary> for PublicTrialSummaryDto {
    fn from(v: PublicTrialSummary) -> Self {
        Self {
            work_unit_key: v.work_unit_key,
            merged_at: v.merged_at,
            lead_time_secs: v.lead_time_secs,
            ci_first_pass: v.ci_first_pass,
            had_rework: v.had_rework,
            allocated_tokens: v.allocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
        }
    }
}

impl From<&PublicSnapshot> for PublicSnapshotDto {
    fn from(v: &PublicSnapshot) -> Self {
        Self {
            repo: v.repo.clone(),
            generated_at: v.generated_at,
            work_unit_count: v.work_unit_count,
            first_pass_count: v.first_pass_count,
            rework_count: v.rework_count,
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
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
        Self {
            repo: v.repo,
            generated_at: v.generated_at,
            work_unit_count: v.work_unit_count,
            first_pass_count: v.first_pass_count,
            rework_count: v.rework_count,
            allocated_tokens: v.allocated_tokens,
            unallocated_tokens: v.unallocated_tokens,
            allocated_cost_micros: v.allocated_cost_micros,
            unallocated_cost_micros: v.unallocated_cost_micros,
            event_count: v.event_count,
            by_account: v
                .by_account
                .into_iter()
                .map(AccountSummaryDto::from)
                .collect(),
            by_model: v.by_model.into_iter().map(ModelSummaryDto::from).collect(),
            events: v
                .events
                .into_iter()
                .map(PublicEventSummaryDto::from)
                .collect(),
            trials: v
                .trials
                .into_iter()
                .map(PublicTrialSummaryDto::from)
                .collect(),
        }
    }
}

impl From<&RunchartTrial> for RunchartTrialDto {
    fn from(v: &RunchartTrial) -> Self {
        Self {
            repo: v.repo.clone(),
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
        Self {
            repo: v.repo.clone(),
            work_unit_key: v.work_unit_key.clone(),
            ci_first_pass: v.ci_first_pass,
            review_round_count: v.review_round_count,
            total_findings: v.total_findings,
            had_rework: v.had_rework,
        }
    }
}

/// Write a [`CollectedBundle`] to `<dir>/bundle.json`.
pub fn write_bundle(dir: &Path, bundle: &CollectedBundle) -> Result<PathBuf, InfraError> {
    fs::create_dir_all(dir)?;
    let path = dir.join(BUNDLE_FILE_NAME);
    let dto = CollectedBundleDto {
        repo: bundle.repo.clone(),
        work_units: bundle.work_units.iter().map(WorkUnitDto::from).collect(),
        ledger: AttributionLedgerDto::from(&bundle.ledger),
        doctor: DoctorReportDto::from(&bundle.doctor),
    };
    let mut json = serde_json::to_string_pretty(&dto)?;
    json.push('\n');
    fs::write(&path, json)?;
    Ok(path)
}

/// Read a [`CollectedBundle`] from `<dir>/bundle.json`.
pub fn read_bundle(dir: &Path) -> Result<CollectedBundle, InfraError> {
    let path = dir.join(BUNDLE_FILE_NAME);
    let content = fs::read_to_string(&path)?;
    let dto: CollectedBundleDto = serde_json::from_str(&content)?;
    let work_units: Vec<WorkUnit> = dto.work_units.into_iter().map(WorkUnit::from).collect();
    let repo = if !dto.repo.is_empty() {
        dto.repo
    } else {
        work_units
            .first()
            .map(|wu| wu.id.repo.clone())
            .unwrap_or_default()
    };
    Ok(CollectedBundle {
        repo,
        work_units,
        ledger: AttributionLedger::from(dto.ledger),
        doctor: DoctorReport::from(dto.doctor),
    })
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
    cost: f64,
    duration: u64,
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
/// emitting one `"trial"` line per work unit and two `"judgement"` lines
/// (`ci_first_pass` and `no_rework`) per judgement.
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
            cost: trial.allocated_cost_micros as f64 / 1_000_000.0,
            duration: trial.lead_time_secs.unwrap_or(0),
        };
        out.push_str(&serde_json::to_string(&line)?);
        out.push('\n');
    }

    for judgement in &export.judgements {
        let ts = at_by_unit
            .get(judgement.work_unit_key.as_str())
            .copied()
            .unwrap_or(0);
        let at = format_unix_rfc3339(ts);

        let ci_line = RunchartJudgementLine {
            v: RUNCHART_EXPORT_VERSION,
            kind: "judgement",
            lens: "ci_first_pass",
            unit: judgement.work_unit_key.as_str(),
            verdict: if judgement.ci_first_pass {
                "good"
            } else {
                "bad"
            },
            at: at.clone(),
        };
        out.push_str(&serde_json::to_string(&ci_line)?);
        out.push('\n');

        let rework_line = RunchartJudgementLine {
            v: RUNCHART_EXPORT_VERSION,
            kind: "judgement",
            lens: "no_rework",
            unit: judgement.work_unit_key.as_str(),
            verdict: if judgement.had_rework { "bad" } else { "good" },
            at,
        };
        out.push_str(&serde_json::to_string(&rework_line)?);
        out.push('\n');
    }

    Ok(out)
}

/// Serialize a [`RunchartExport`] to pretty JSON with `"v": 1`.
pub fn format_runchart_json(export: &RunchartExport) -> Result<String, InfraError> {
    let payload = RunchartExportPayload::from_export(export);
    let mut json = serde_json::to_string_pretty(&payload)?;
    json.push('\n');
    Ok(json)
}

/// Serialize a [`DoctorReport`] to pretty JSON.
pub fn format_doctor_json(report: &DoctorReport) -> Result<String, InfraError> {
    let dto = DoctorReportDto::from(report);
    let mut json = serde_json::to_string_pretty(&dto)?;
    json.push('\n');
    Ok(json)
}

/// Serialize a [`ProcessEvent`] to pretty JSON.
pub fn format_event_json(event: &ProcessEvent) -> Result<String, InfraError> {
    let dto = ProcessEventDto::from(event);
    let mut json = serde_json::to_string_pretty(&dto)?;
    json.push('\n');
    Ok(json)
}
