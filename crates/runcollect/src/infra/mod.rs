//! Adapters implementing the ports of [`runcollect_core::app`] with real I/O.
//!
//! Covers reading `tokenprobe` JSONL ledgers, querying Git delivery and
//! rework metadata, persisting process events, writing `runchart` inputs, and
//! running fail-closed leak checks before writing public snapshot JSON.
//!
//! External formats and errors are translated at this boundary so that
//! `runcollect-core` never sees raw I/O types or external error formats.

pub mod accounts_view;
pub mod charge_file;
pub mod clock;
pub mod dto;
pub mod event_store;
pub mod fact_source;
pub mod fact_store;
pub mod git_source;
pub mod item_file;
pub mod sample_view;
pub mod snapshot_sink;
pub mod token_source;

pub use accounts_view::format_accounts_json;
pub use charge_file::read_charges;
pub use clock::{FixedClock, SystemClock};
pub use dto::{
    AccountSummaryDto, BUNDLE_FILE_NAME, BUNDLE_VERSION, DoctorReportDto, InfraError,
    ModelSummaryDto, NotShownDto, OverallReportDto, ProcessEventDto, ProcessEventKindDto,
    PublicEventSummaryDto, PublicSnapshotDto, PublicTrialSummaryDto, RUNCHART_EXPORT_VERSION,
    RUNCHART_PAYLOAD_VERSION, RepoReportDto, RowTotalsDto, RunchartExportPayload,
    RunchartJudgementDto, RunchartTrialDto, SNAPSHOT_VERSION, format_doctor_json,
    format_event_json, format_overall_doctor_json, format_runchart_json, format_runchart_jsonl,
    format_unix_rfc3339, read_bundle, write_bundle,
};
pub use event_store::JsonlEventStore;
pub use fact_source::{OutsideSource, read_ledgers};
pub use fact_store::JsonlFactStore;
pub use git_source::{
    DEFAULT_FALLBACK_WINDOW_SECS, DEFAULT_REWORK_WINDOW_DAYS, GitCliSource, GitRepo,
    build_work_units, build_work_units_with_ci, build_work_units_with_options, parse_gh_runs_json,
    parse_git_log, parse_remote_slug, read_repo_list,
};
pub use item_file::{parse_items, read_items};
pub use sample_view::format_samples_jsonl;
pub use snapshot_sink::FileSnapshotSink;
pub use token_source::{JsonlTokenSource, parse_price_table, parse_rfc3339_unix, read_price_table};

pub use runcollect_core::price::{ModelPrice, PriceTable, TokenCounts};
pub use runcollect_core::work::GitCommit;
