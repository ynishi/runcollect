//! Adapters implementing the ports of [`runcollect_core::app`] with real I/O.
//!
//! Covers reading `tokenprobe` JSONL ledgers, querying Git delivery and
//! rework metadata, persisting process events, writing `runchart` inputs, and
//! running fail-closed leak checks before writing public snapshot JSON.
//!
//! External formats and errors are translated at this boundary so that
//! `runcollect-core` never sees raw I/O types or external error formats.

pub mod clock;
pub mod dto;
pub mod event_store;
pub mod git_source;
pub mod snapshot_sink;
pub mod token_source;

pub use clock::{FixedClock, SystemClock};
pub use dto::{
    AccountSummaryDto, BUNDLE_FILE_NAME, CollectedBundle, DoctorReportDto, InfraError,
    ModelSummaryDto, ProcessEventDto, ProcessEventKindDto, PublicEventSummaryDto,
    PublicSnapshotDto, PublicTrialSummaryDto, RUNCHART_EXPORT_VERSION, RunchartExportPayload,
    RunchartJudgementDto, RunchartTrialDto, format_doctor_json, format_event_json,
    format_runchart_json, format_runchart_jsonl, format_unix_rfc3339, read_bundle, write_bundle,
};
pub use event_store::JsonlEventStore;
pub use git_source::{
    GitCliSource, GitCommit, build_work_units, build_work_units_with_ci,
    build_work_units_with_options, parse_gh_runs_json, parse_git_log, parse_remote_slug,
};
pub use snapshot_sink::FileSnapshotSink;
pub use token_source::{JsonlTokenSource, ModelPrice, PriceTable, parse_rfc3339_unix};
