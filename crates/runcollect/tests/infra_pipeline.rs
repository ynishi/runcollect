//! End-to-end integration tests for `runcollect::infra` adapters and pipeline.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use runcollect::app::{
    AppError, EventStore, GitSource, TokenSource, collect, diagnose, export_runchart,
    publish_snapshot, record_event,
};
use runcollect::domain::{
    AttributionMethod, CommitHash, DomainError, ProcessEventKind, RepoName, UnattributedRow,
    WorkMarks, WorkUnit, build_process_timeline, new_work_unit, new_work_unit_id,
};
use runcollect::infra::{
    CollectedBundle, FileSnapshotSink, FixedClock, GitCommit, JsonlEventStore, JsonlTokenSource,
    PriceTable, RunchartExportPayload, build_work_units, build_work_units_with_ci,
    build_work_units_with_options, format_runchart_json, format_runchart_jsonl,
    format_unix_rfc3339, parse_gh_runs_json, parse_git_log, parse_remote_slug, parse_rfc3339_unix,
    read_bundle, write_bundle,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "runcollect-itest-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StubGitSource {
    units: Vec<WorkUnit>,
}

impl GitSource for StubGitSource {
    fn read_work_units(&self) -> Result<Vec<WorkUnit>, AppError> {
        Ok(self.units.clone())
    }
}

#[test]
fn token_source_none_returns_empty_and_pipeline_runs_end_to_end() {
    let tmp = TempDirGuard::new("pipeline");
    let ledger_path = tmp.path().join("tokenprobe.jsonl");
    let events_path = tmp.path().join("events.jsonl");
    let bundle_dir = tmp.path().join("out");
    let snapshot_path = tmp.path().join("public.json");

    let ledger_jsonl = concat!(
        r##"{"call_id":"c1","account":"acct-a","model":"m-1","tokens":1200,"cost_micros":3500,"tags":["#issue:42","#repo:acme/demo"],"timestamp":1050}"##,
        "\n",
        r##"{"id":"c2","account":"acct-a","model":"m-1","input_tokens":300,"output_tokens":200,"cost_usd":0.0025,"tags":["#commit:abc1234"],"timestamp":2050}"##,
        "\n",
        r#"{"call_id":"c3","account":"acct-a","model":"m-1","tokens":500,"cost_micros":1000,"tags":[],"timestamp":1500}"#,
        "\n",
        r#"{"call_id":"c4","account":"acct-a","model":"m-1","tokens":400,"cost_micros":800,"tags":[],"timestamp":99999}"#,
        "\n",
    );
    fs::write(&ledger_path, ledger_jsonl).expect("write dummy ledger");

    let wu_issue = new_work_unit(
        new_work_unit_id("acme/demo".to_string(), "acme/demo#42".to_string()).expect("valid id"),
        vec!["1111111".to_string()],
        1000,
        Some(2000),
        true,
    );
    let wu_commit = new_work_unit(
        new_work_unit_id("acme/demo".to_string(), "abc1234".to_string()).expect("valid id"),
        vec!["abc1234".to_string()],
        2000,
        Some(2500),
        false,
    );
    let git_source = StubGitSource {
        units: vec![wu_issue, wu_commit],
    };

    // Empty token source returns 0 rows.
    let empty_facts =
        collect(3600, &git_source, &JsonlTokenSource::new(None)).expect("collect with no ledger");
    assert_eq!(empty_facts.ledger.rows.len(), 0);

    // Real JSONL token source attributes explicit tags, fallback window, and unallocated rows.
    let token_source = JsonlTokenSource::new(Some(ledger_path));
    let facts = collect(3600, &git_source, &token_source).expect("collect with ledger");
    assert_eq!(facts.ledger.rows.len(), 4);
    assert_eq!(facts.ledger.rows[0].method, AttributionMethod::ExplicitTag);
    assert_eq!(
        facts.ledger.rows[0].work_unit_key.as_deref(),
        Some("acme/demo#42")
    );
    assert_eq!(facts.ledger.rows[1].method, AttributionMethod::ExplicitTag);
    assert_eq!(
        facts.ledger.rows[1].work_unit_key.as_deref(),
        Some("abc1234")
    );
    assert_eq!(facts.ledger.rows[1].tokens, 500);
    assert_eq!(facts.ledger.rows[1].cost_micros, 2500);
    assert_eq!(
        facts.ledger.rows[2].method,
        AttributionMethod::TimeWindowFallback
    );
    assert_eq!(facts.ledger.rows[3].method, AttributionMethod::Unallocated);

    let report = diagnose(&facts.ledger);
    assert!(report.conservation_ok);
    assert_eq!(report.total_tokens, 2600);
    assert_eq!(report.allocated_tokens, 2200);
    assert_eq!(report.unallocated_tokens, 400);

    // Persist and reload bundle.json.
    let bundle = CollectedBundle {
        repo: "acme/demo".to_string(),
        work_units: facts.work_units,
        ledger: facts.ledger,
        doctor: report,
    };
    write_bundle(&bundle_dir, &bundle).expect("write bundle");
    let reloaded = read_bundle(&bundle_dir).expect("read bundle");
    assert_eq!(reloaded, bundle);

    // Export runchart JSON (v = 1) and JSONL (v = 1).
    let export = export_runchart(&reloaded.work_units, &reloaded.ledger);
    let export_json = format_runchart_json(&export).expect("format runchart json");
    let parsed_export: RunchartExportPayload =
        serde_json::from_str(&export_json).expect("parse runchart json");
    assert_eq!(parsed_export.v, 1);
    assert_eq!(parsed_export.trials.len(), 2);
    assert_eq!(parsed_export.judgements.len(), 2);
    assert_eq!(parsed_export.trials[0].allocated_tokens, 1700);
    assert_eq!(parsed_export.trials[1].allocated_tokens, 500);

    let export_jsonl = format_runchart_jsonl(&export).expect("format runchart jsonl");
    let jsonl_lines: Vec<serde_json::Value> = export_jsonl
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
        .collect();
    // 2 trials + 2 judgements * 2 lenses = 6 lines.
    assert_eq!(jsonl_lines.len(), 6);
    assert_eq!(jsonl_lines[0]["v"], 1);
    assert_eq!(jsonl_lines[0]["kind"], "trial");
    assert_eq!(jsonl_lines[0]["id"], "t-acme/demo#42");
    assert_eq!(jsonl_lines[0]["unit"], "acme/demo#42");
    assert_eq!(jsonl_lines[0]["cell"], "collect");
    assert_eq!(jsonl_lines[0]["at"], "1970-01-01T00:33:20Z");
    assert_eq!(jsonl_lines[0]["duration"], 1000);
    assert_eq!(jsonl_lines[2]["kind"], "judgement");
    assert_eq!(jsonl_lines[2]["lens"], "ci_first_pass");
    assert_eq!(jsonl_lines[2]["verdict"], "good");
    assert_eq!(jsonl_lines[3]["lens"], "no_rework");
    assert_eq!(jsonl_lines[3]["verdict"], "good");
    assert_eq!(jsonl_lines[4]["lens"], "ci_first_pass");
    assert_eq!(jsonl_lines[4]["verdict"], "bad");

    // Record and read back process events via JsonlEventStore.
    let mut store = JsonlEventStore::new(&events_path);
    assert!(store.read_events().expect("missing file ok").is_empty());
    record_event(
        "evt-1".to_string(),
        ProcessEventKind::ModelChange,
        "Upgrade model".to_string(),
        "acme/demo".to_string(),
        &FixedClock(1500),
        &mut store,
    )
    .expect("append event 1");
    record_event(
        "evt-2".to_string(),
        ProcessEventKind::JigChange,
        "Enable arch-lint".to_string(),
        "acme/demo".to_string(),
        &FixedClock(1800),
        &mut store,
    )
    .expect("append event 2");
    let events = store.read_events().expect("read events");
    assert_eq!(events.len(), 2);
    let timeline = build_process_timeline(events).expect("build timeline");

    // Publish snapshot to FileSnapshotSink (allowed repo succeeds).
    let mut sink = FileSnapshotSink::new(&snapshot_path);
    let summary = publish_snapshot(
        reloaded.repo.clone(),
        &reloaded.work_units,
        &reloaded.ledger,
        &timeline,
        &["acme/demo".to_string()],
        &FixedClock(3000),
        &mut sink,
    )
    .expect("publish allowed snapshot");
    assert_eq!(summary.work_unit_count, 2);
    assert_eq!(summary.first_pass_count, 1);
    assert_eq!(summary.event_count, 2);
    let written = fs::read_to_string(&snapshot_path).expect("read written snapshot");
    let snapshot_val: serde_json::Value =
        serde_json::from_str(&written).expect("valid snapshot json");
    assert_eq!(snapshot_val["repo"], "acme/demo");
    assert_eq!(snapshot_val["generated_at"], 3000);
    assert_eq!(snapshot_val["allocated_tokens"], 2200);
    assert_eq!(snapshot_val["by_account"][0]["account"], "acct-a");
    assert_eq!(snapshot_val["by_account"][0]["tokens"], 2600);
    assert_eq!(snapshot_val["by_model"][0]["model"], "m-1");
    assert_eq!(snapshot_val["events"].as_array().map(Vec::len), Some(2));
    assert_eq!(snapshot_val["trials"].as_array().map(Vec::len), Some(2));

    // Disallowed repo fails closed without creating output file.
    let denied_path = tmp.path().join("denied.json");
    let mut denied_sink = FileSnapshotSink::new(&denied_path);
    let err = publish_snapshot(
        "acme/private".to_string(),
        &reloaded.work_units,
        &reloaded.ledger,
        &timeline,
        &["acme/demo".to_string()],
        &FixedClock(3000),
        &mut denied_sink,
    )
    .expect_err("disallowed repo must fail");
    assert_eq!(
        err,
        AppError::Domain(DomainError::RepoNotAllowed {
            repo: "acme/private".to_string()
        })
    );
    assert!(!denied_path.exists());
}

#[test]
fn git_log_parsing_groups_issues_and_detects_rework() {
    let raw_log = concat!(
        "\x1eaaaa1111\x1faaaa111\x1f1000\x1ffeat: implement parser (#12)\x1f\n",
        "src/parser.rs\n",
        "\x1ebbbb2222\x1fbbbb222\x1f1200\x1ftest: cover parser (#12)\x1f\n",
        "src/parser.rs\n",
        "\x1ecccc3333\x1fcccc333\x1f2000\x1ffix: handle edge case in parser\x1f\n",
        "src/parser.rs\n",
        "\x1edddd4444\x1fdddd444\x1f900000\x1ffix(parser): late cleanup\x1f\n",
        "src/parser.rs\n",
    );

    let commits: Vec<GitCommit> = parse_git_log(raw_log).expect("parse git log");
    assert_eq!(commits.len(), 4);

    let units = build_work_units("acme/demo", 3600, &commits).expect("build work units");
    assert_eq!(units.len(), 3);
    assert_eq!(units[0].id.key, "acme/demo#12");
    assert_eq!(units[0].commits, vec!["aaaa111", "bbbb222"]);
    assert_eq!(units[0].started_at, 1000);
    assert_eq!(units[0].merged_at, Some(1200));

    let rework = units[0]
        .judgement
        .rework
        .as_ref()
        .expect("rework recorded within window");
    assert_eq!(rework.rework_at, 2000);
    assert_eq!(rework.reason, "fix");

    // Late fix outside 3600s window must not mark cccc333 as reworked.
    assert_eq!(units[1].id.key, "cccc333");
    assert!(units[1].judgement.rework.is_none());

    assert_eq!(
        parse_remote_slug("https://github.com/acme/demo.git").as_deref(),
        Some("acme/demo")
    );
    assert_eq!(
        parse_remote_slug("git@github.com:acme/demo.git").as_deref(),
        Some("acme/demo")
    );
}

#[test]
fn tokenprobe_rows_real_schema_and_rfc3339_roundtrip() {
    let tmp = TempDirGuard::new("tokenprobe-real");
    let ledger_path = tmp.path().join("rows.jsonl");

    let real_jsonl = concat!(
        r#"{"tokenprobe_rows":{"version":1}}"#,
        "\n",
        r#"{"row":"tool_call","call":"tc-1","at":"2026-01-15T12:00:00Z"}"#,
        "\n",
        r#"{"row":"call","call":"call-1","account":{"unlabelled":{}},"model":"claude-sonnet-4","tokens":{"input":100,"output":50,"cache_read":25,"cache_write":15},"reported_cost":"$0.0125","at":"2026-01-15T12:30:45.123Z"}"#,
        "\n",
        r#"{"row":"call","id":"call-2","account":{"name":"work-acct"},"model":"gpt-5","tokens":{"input":200,"output":100},"reported_cost":"0.005","at":"2026-01-15T21:30:45+09:00"}"#,
        "\n",
        r#"{"row":"call","call_id":"call-3","account":"direct-acct","model":"gemini-2.5","tokens":333,"reported_cost":"unknown","at":"2026-01-15T07:30:45-05:00"}"#,
        "\n",
        r#"{"end":{}}"#,
        "\n",
    );
    fs::write(&ledger_path, real_jsonl).expect("write real tokenprobe jsonl");

    let source = JsonlTokenSource::new(Some(ledger_path));
    let rows = source.read_rows().expect("read real schema rows");
    assert_eq!(rows.len(), 3);

    let expected_ts = parse_rfc3339_unix("2026-01-15T12:30:45Z").expect("valid rfc3339");
    assert_eq!(format_unix_rfc3339(expected_ts), "2026-01-15T12:30:45Z");
    assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00Z");

    assert_eq!(rows[0].call_id, "call-1");
    assert_eq!(rows[0].account, "unlabelled");
    assert_eq!(rows[0].model, "claude-sonnet-4");
    assert_eq!(rows[0].tokens, 190);
    assert_eq!(rows[0].cost_micros, 12_500);
    assert_eq!(rows[0].timestamp, expected_ts);

    assert_eq!(rows[1].call_id, "call-2");
    assert_eq!(rows[1].account, "work-acct");
    assert_eq!(rows[1].tokens, 300);
    assert_eq!(rows[1].cost_micros, 5_000);
    assert_eq!(rows[1].timestamp, expected_ts);

    assert_eq!(rows[2].call_id, "call-3");
    assert_eq!(rows[2].account, "direct-acct");
    assert_eq!(rows[2].tokens, 333);
    assert_eq!(rows[2].cost_micros, 0);
    assert_eq!(rows[2].timestamp, expected_ts);
}

#[test]
fn parse_gh_runs_json_and_apply_ci_status_to_work_units() {
    let gh_json = r#"[
        {"headSha":"aaaa1111","conclusion":null},
        {"headSha":"aaaa1111","conclusion":"failure"},
        {"headSha":"aaaa1111","conclusion":"success"},
        {"headSha":"bbbb2222","conclusion":"success"},
        {"headSha":"cccc3333","conclusion":"timed_out"}
    ]"#;
    let ci_map = parse_gh_runs_json(gh_json);
    assert_eq!(ci_map.get("aaaa1111"), Some(&false));
    assert_eq!(ci_map.get("bbbb2222"), Some(&true));
    assert_eq!(ci_map.get("cccc3333"), Some(&false));
    assert_eq!(ci_map.get("dddd4444"), None);

    let commits = vec![
        GitCommit {
            hash: "aaaa1111".to_string(),
            short_hash: "aaaa111".to_string(),
            timestamp: 1_000,
            subject: "feat: first (#5)".to_string(),
            files: vec!["src/a.rs".to_string()],
        },
        GitCommit {
            hash: "bbbb2222".to_string(),
            short_hash: "bbbb222".to_string(),
            timestamp: 2_000,
            subject: "feat: second".to_string(),
            files: vec!["src/b.rs".to_string()],
        },
        GitCommit {
            hash: "dddd4444".to_string(),
            short_hash: "dddd444".to_string(),
            timestamp: 3_000,
            subject: "chore: no ci run".to_string(),
            files: vec!["README.md".to_string()],
        },
    ];
    let units =
        build_work_units_with_ci("acme/demo", 3600, &commits, &ci_map).expect("build with ci");
    assert_eq!(units.len(), 3);
    assert!(!units[0].judgement.ci_first_pass);
    assert!(units[1].judgement.ci_first_pass);
    // Missing SHA falls back to true.
    assert!(units[2].judgement.ci_first_pass);
}

#[test]
fn token_source_prefers_account_path_and_applies_price_table_fallback() {
    let tmp = TempDirGuard::new("account-path-prices");
    let ledger_path = tmp.path().join("rows.jsonl");
    let prices_wrapped_path = tmp.path().join("prices_wrapped.json");
    let prices_flat_path = tmp.path().join("prices_flat.json");

    let jsonl = concat!(
        r#"{"row":"call","call":"c-path","account":{"id":"uuid-1","path":["work","feat"]},"model":"claude-sonnet-4-5-20250929","tokens":{"input":1000,"output":200,"cache_read":500,"cache_write":100},"at":"2026-01-15T12:00:00Z"}"#,
        "\n",
        r#"{"row":"call","call":"c-empty-path","account":{"id":"uuid-2","path":[]},"model":"claude-sonnet-4","tokens":{"input":1000,"output":100},"reported_cost":"unknown","at":"2026-01-15T12:01:00Z"}"#,
        "\n",
        r#"{"row":"call","call":"c-reported","account":{"id":"uuid-3","path":["ops"]},"model":"claude-sonnet-4-5-20250929","tokens":{"input":1000,"output":200},"reported_cost":"$0.05","at":"2026-01-15T12:02:00Z"}"#,
        "\n",
    );
    fs::write(&ledger_path, jsonl).expect("write jsonl");

    // Wrapped `{"models": {...}}` format with prefix-matched versioned model key.
    let prices_wrapped = r#"{
        "models": {
            "claude-sonnet-4": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75},
            "claude-sonnet-4-5": {"input": 4.0, "output": 20.0, "cache_read": 0.4, "cache_write": 5.0}
        }
    }"#;
    fs::write(&prices_wrapped_path, prices_wrapped).expect("write wrapped prices");
    let table_wrapped = PriceTable::from_file(&prices_wrapped_path).expect("load wrapped prices");

    // Flat top-level `{"<model>": {...}}` format must parse identically.
    let prices_flat = r#"{
        "claude-sonnet-4": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75},
        "claude-sonnet-4-5": {"input": 4.0, "output": 20.0, "cache_read": 0.4, "cache_write": 5.0}
    }"#;
    fs::write(&prices_flat_path, prices_flat).expect("write flat prices");
    let table_flat = PriceTable::from_file(&prices_flat_path).expect("load flat prices");
    assert_eq!(table_wrapped, table_flat);

    let source = JsonlTokenSource::new(Some(ledger_path)).with_prices(table_wrapped);
    let rows = source.read_rows().expect("read rows with prices");
    assert_eq!(rows.len(), 3);

    // account.path joined with "/" takes priority over id; longest prefix `claude-sonnet-4-5` applies:
    // 1000*4.0 + 200*20.0 + 500*0.4 + 100*5.0 = 4000 + 4000 + 200 + 500 = 8700 micros.
    assert_eq!(rows[0].account, "work/feat");
    assert_eq!(rows[0].cost_micros, 8_700);

    // Empty path falls back to id; exact match `claude-sonnet-4` applies:
    // 1000*3.0 + 100*15.0 = 4500 micros.
    assert_eq!(rows[1].account, "uuid-2");
    assert_eq!(rows[1].cost_micros, 4_500);

    // Non-zero reported_cost ($0.05 = 50_000 micros) is preserved without price-table override.
    assert_eq!(rows[2].account, "ops");
    assert_eq!(rows[2].cost_micros, 50_000);
}

#[test]
fn rework_by_file_overlap_detects_non_fix_followups_within_window() {
    let commits = vec![
        GitCommit {
            hash: "aaaa1111".to_string(),
            short_hash: "aaaa111".to_string(),
            timestamp: 1_000,
            subject: "feat: initial implementation".to_string(),
            files: vec!["src/engine.rs".to_string()],
        },
        GitCommit {
            hash: "bbbb2222".to_string(),
            short_hash: "bbbb222".to_string(),
            timestamp: 2_000,
            subject: "refactor: adjust engine logic".to_string(),
            files: vec!["src/engine.rs".to_string()],
        },
        GitCommit {
            hash: "cccc3333".to_string(),
            short_hash: "cccc333".to_string(),
            timestamp: 2_500,
            subject: "feat: unrelated module".to_string(),
            files: vec!["src/other.rs".to_string()],
        },
        GitCommit {
            hash: "dddd4444".to_string(),
            short_hash: "dddd444".to_string(),
            timestamp: 50_000,
            subject: "chore: late touch outside window".to_string(),
            files: vec!["src/other.rs".to_string()],
        },
    ];
    let empty_ci = std::collections::HashMap::new();

    // Default (rework_by_file_overlap = false): refactor does not mark rework.
    let default_units =
        build_work_units_with_options("acme/demo", 3_600, &commits, &empty_ci, false)
            .expect("build default");
    assert!(default_units[0].judgement.rework.is_none());

    // Enabled (rework_by_file_overlap = true): bbbb222 marks aaaa111 as reworked.
    let overlap_units =
        build_work_units_with_options("acme/demo", 3_600, &commits, &empty_ci, true)
            .expect("build overlap");
    let rework = overlap_units[0]
        .judgement
        .rework
        .as_ref()
        .expect("file-overlap rework recorded");
    assert_eq!(rework.rework_at, 2_000);
    assert_eq!(rework.reason, "file-overlap");

    // Unrelated file or commit outside window does not mark rework.
    assert!(overlap_units[1].judgement.rework.is_none());
    assert!(overlap_units[2].judgement.rework.is_none());
}

/// A unit of `acme/demo` whose time window holds none of the calls below.
fn distant_unit(key: &str) -> WorkUnit {
    distant_unit_of(key, "1111111")
}

/// [`distant_unit`] holding `commit`.
fn distant_unit_of(key: &str, commit: &str) -> WorkUnit {
    new_work_unit(
        new_work_unit_id("acme/demo".to_string(), key.to_string()).expect("valid id"),
        vec![commit.to_string()],
        1000,
        Some(2000),
        true,
    )
}

fn read_ledger(lines: &[&str]) -> Result<Vec<UnattributedRow>, AppError> {
    let tmp = TempDirGuard::new("ledger");
    let ledger_path = tmp.path().join("rows.jsonl");
    fs::write(&ledger_path, lines.join("\n")).expect("write ledger");
    JsonlTokenSource::new(Some(ledger_path)).read_rows()
}

/// A call line; `tags_field` is empty or starts with a comma.
fn call_line(tags_field: &str) -> String {
    format!(r#"{{"row":"call","call":"c1","at":"2026-01-15T12:00:00Z"{tags_field}}}"#)
}

fn marks_of(tags_field: &str) -> WorkMarks {
    let line = call_line(tags_field);
    let mut rows = read_ledger(&[line.as_str()]).expect("read ledger");
    assert_eq!(rows.len(), 1);
    rows.remove(0).marks
}

/// Marks of `#issue:42` in the repositories `names`.
fn issue_42_in(names: &[&str]) -> WorkMarks {
    WorkMarks {
        repos: names
            .iter()
            .map(|name| RepoName::parse(name).expect("valid name"))
            .collect(),
        numbers: vec!["42".to_string()],
        ..WorkMarks::default()
    }
}

/// The fixture is the output of tokenprobe 0.3.0 `rows` over made-up records.
/// Do not edit it by hand; make it again.
#[test]
fn tokenprobe_rows_v1_output_is_attributed_by_its_tags() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tokenprobe-rows-v1.jsonl");
    let git_source = StubGitSource {
        units: vec![
            distant_unit_of("abc1234", "abc1234"),
            distant_unit_of("acme/demo#42", "def5678"),
            distant_unit("acme/demo#43"),
        ],
    };

    let facts = collect(3600, &git_source, &JsonlTokenSource::new(Some(fixture)))
        .expect("collect the fixture");

    let attributed: Vec<(Option<&str>, &AttributionMethod)> = facts
        .ledger
        .rows
        .iter()
        .map(|row| (row.work_unit_key.as_deref(), &row.method))
        .collect();
    assert_eq!(
        attributed,
        [
            (Some("abc1234"), &AttributionMethod::ExplicitTag),
            (Some("acme/demo#42"), &AttributionMethod::ExplicitTag),
            (Some("acme/demo#43"), &AttributionMethod::ExplicitTag),
            (Some("acme/demo#42"), &AttributionMethod::ExplicitTag),
            (None, &AttributionMethod::Unallocated),
        ]
    );
}

#[test]
fn issue_number_of_another_repo_is_not_taken_for_the_collected_one() {
    let tmp = TempDirGuard::new("other-repo");
    let ledger_path = tmp.path().join("rows.jsonl");
    let line = call_line(r##","tags":["#issue:42","#repo:other/x"]"##);
    fs::write(&ledger_path, &line).expect("write ledger");
    let source = JsonlTokenSource::new(Some(ledger_path));

    let rows = source.read_rows().expect("read ledger");
    assert_eq!(rows[0].marks, issue_42_in(&["other/x"]));

    let git_source = StubGitSource {
        units: vec![distant_unit("acme/demo#42")],
    };
    let facts = collect(3600, &git_source, &source).expect("collect");
    assert_eq!(facts.ledger.rows[0].method, AttributionMethod::Unallocated);
}

#[test]
fn tags_are_read_as_marks() {
    assert_eq!(marks_of(r##","tags":["#issue:42"]"##), issue_42_in(&[]));
    assert_eq!(
        marks_of(r##","tags":["#issue:42","#commit:abc1234"]"##),
        WorkMarks {
            commits: vec![CommitHash::parse("abc1234").expect("valid hash")],
            ..issue_42_in(&[])
        }
    );
    assert_eq!(
        marks_of(r##","tags":["#issue:42","#repo:acme/demo","#repo:other/x"]"##),
        issue_42_in(&["acme/demo", "other/x"])
    );
    assert_eq!(
        marks_of(r##","tags":["#issue:42","#repo:acme/demo","#repo:acme/demo"]"##),
        issue_42_in(&["acme/demo", "acme/demo"])
    );
    assert_eq!(marks_of(r#","tags":null"#), WorkMarks::default());
    assert_eq!(marks_of(""), WorkMarks::default());
}

#[test]
fn a_tag_that_is_not_a_hash_or_a_number_is_no_mark() {
    assert_eq!(
        marks_of(r##","tags":["#commit:HEAD","#issue:abc","#refactor"]"##),
        WorkMarks::default()
    );
}

#[test]
fn ledger_of_an_unknown_or_incomplete_shape_is_an_error() {
    let header = r#"{"tokenprobe_rows":{"version":1}}"#;
    let end = r#"{"end":{}}"#;
    let tags_string = call_line(r##","tags":"#commit:abc1234""##);
    let element_number = call_line(r#","tags":[1]"#);
    let element_without_tag = call_line(r#","tags":[{"from":[]}]"#);
    let call = call_line("");
    let cases: [(&[&str], &str); 10] = [
        (
            &[r#"{"tokenprobe_rows":{"version":2}}"#, end],
            "found `version` 2",
        ),
        (&[r#"{"tokenprobe_rows":{}}"#, end], "found no `version`"),
        (&[r#"{"tokenprobe_rows":1}"#, end], "found 1"),
        (&[header, &call], "no `end` line"),
        (
            &[header, header, end],
            "second `tokenprobe_rows` header on line 2",
        ),
        (&[header, end, &call], "line 3"),
        (&[header, end, header, end], "line 3"),
        (&[&call, &tags_string], "not an array on line 2"),
        (&[&call, &element_number], "on line 2"),
        (&[&call, &element_without_tag], "on line 2"),
    ];
    for (lines, said) in cases {
        match read_ledger(lines) {
            Err(AppError::TokenSource(message)) => {
                assert!(message.contains(said), "{lines:?} said {message:?}");
            }
            other => panic!("{lines:?} gave {other:?}"),
        }
    }
}
