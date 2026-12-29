//! End-to-end integration tests for `runcollect::infra` adapters and pipeline.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use runcollect::app::{
    AppError, EventStore, GitSource, TokenSource, collect, diagnose_repo, export_runchart,
    publish_snapshot, record_event,
};
use runcollect::domain::{
    CommitHash, DomainError, MatchedBy, Placement, ProcessEventKind, RepoName, RepoWork,
    UnattributedRow, WorkMarks, WorkUnit, build_process_timeline, new_attribution_ledger,
    new_collected_facts, new_repo_work, new_work_unit, new_work_unit_id, select_repo,
};
use runcollect::infra::{
    FileSnapshotSink, FixedClock, GitCommit, JsonlEventStore, JsonlTokenSource,
    RunchartExportPayload, build_work_units, build_work_units_with_ci,
    build_work_units_with_options, format_runchart_json, format_runchart_jsonl,
    format_unix_rfc3339, parse_gh_runs_json, parse_git_log, parse_price_table, parse_remote_slug,
    parse_rfc3339_unix, read_bundle, read_price_table, write_bundle,
};

fn repo(name: &str) -> RepoName {
    RepoName::parse(name).expect("valid name")
}

/// A unit of `acme/demo`, by a mark.
fn tagged(key: &str) -> Placement {
    in_unit(key, MatchedBy::Mark)
}

fn in_unit(key: &str, by: MatchedBy) -> Placement {
    Placement::Unit {
        unit: new_work_unit_id(repo("acme/demo"), key.to_string()).expect("valid id"),
        by,
    }
}

fn unplaced(names: &[&str]) -> Placement {
    Placement::Unplaced {
        repos: names.iter().map(|name| repo(name)).collect(),
    }
}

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

/// The work of `acme/demo`, with windows of 3600 seconds.
struct StubGitSource {
    units: Vec<WorkUnit>,
}

impl GitSource for StubGitSource {
    fn read_repos(&self) -> Result<Vec<RepoWork>, AppError> {
        Ok(vec![new_repo_work(
            repo("acme/demo"),
            3_600,
            3_600,
            self.units.clone(),
        )?])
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
        new_work_unit_id(repo("acme/demo"), "acme/demo#42".to_string()).expect("valid id"),
        vec!["1111111".to_string()],
        1000,
        Some(2000),
        Some(true),
    );
    let wu_commit = new_work_unit(
        new_work_unit_id(repo("acme/demo"), "abc1234".to_string()).expect("valid id"),
        vec!["abc1234".to_string()],
        2000,
        Some(2500),
        Some(false),
    );
    let git_source = StubGitSource {
        units: vec![wu_issue, wu_commit],
    };
    let clock = FixedClock(1_000_000);

    // Empty token source returns 0 rows.
    let empty_facts = collect(
        true,
        &clock,
        &git_source,
        &JsonlTokenSource::new(Vec::new()),
    )
    .expect("collect with no ledger");
    assert_eq!(empty_facts.ledger().rows.len(), 0);

    // Real JSONL token source attributes explicit tags, fallback window, and unallocated rows.
    let token_source = JsonlTokenSource::new(vec![ledger_path]);
    let facts = collect(true, &clock, &git_source, &token_source).expect("collect with ledger");
    let rows = &facts.ledger().rows;
    let placements: Vec<&Placement> = rows.iter().map(|row| &row.placement).collect();
    assert_eq!(
        placements,
        [
            &tagged("acme/demo#42"),
            &tagged("abc1234"),
            &in_unit("acme/demo#42", MatchedBy::Time),
            &unplaced(&[]),
        ]
    );
    assert_eq!(rows[1].tokens, 500);
    assert_eq!(rows[1].cost_micros, Some(2500));

    // Persist and reload bundle.json.
    write_bundle(&bundle_dir, &facts).expect("write bundle");
    let reloaded = read_bundle(&bundle_dir).expect("read bundle");
    assert_eq!(reloaded, facts);
    let view = select_repo(&reloaded, None).expect("one repository");

    let report = diagnose_repo(&view);
    assert_eq!(report.total.tokens, 2600);
    assert_eq!(report.allocated.tokens, 2200);
    assert_eq!(report.unallocated.tokens, 400);

    // Export runchart JSON (v = 2) and JSONL (v = 1).
    let export = export_runchart(&view);
    let export_json = format_runchart_json(&export).expect("format runchart json");
    let parsed_export: RunchartExportPayload =
        serde_json::from_str(&export_json).expect("parse runchart json");
    assert_eq!(parsed_export.v, 2);
    assert_eq!(parsed_export.trials.len(), 2);
    // 2 units * 3 lenses.
    assert_eq!(parsed_export.judgements.len(), 6);
    assert_eq!(parsed_export.trials[0].allocated_tokens, Some(1700));
    assert_eq!(parsed_export.trials[1].allocated_tokens, Some(500));

    let export_jsonl = format_runchart_jsonl(&export).expect("format runchart jsonl");
    let jsonl_lines: Vec<serde_json::Value> = export_jsonl
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
        .collect();
    // 2 trials + 2 units * 2 lenses = 6 lines.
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
        repo("acme/demo"),
        &FixedClock(1500),
        &mut store,
    )
    .expect("append event 1");
    record_event(
        "evt-2".to_string(),
        ProcessEventKind::JigChange,
        "Enable arch-lint".to_string(),
        repo("acme/demo"),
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
        &view,
        &timeline,
        &[repo("acme/demo")],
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
    let private = new_collected_facts(
        0,
        None,
        vec![repo("acme/private")],
        false,
        Vec::new(),
        new_attribution_ledger(),
    )
    .expect("facts of a private repository");
    let err = publish_snapshot(
        &select_repo(&private, None).expect("one repository"),
        &timeline,
        &[repo("acme/demo")],
        &FixedClock(3000),
        &mut denied_sink,
    )
    .expect_err("disallowed repo must fail");
    assert_eq!(
        err,
        AppError::Domain(DomainError::RepoNotAllowed {
            repo: repo("acme/private")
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

    let units = build_work_units(&repo("acme/demo"), 3600, &commits).expect("build work units");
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
        r#"{"row":"call","call_id":"call-3","account":"direct-acct","model":"gemini-2.5","tokens":333,"reported_cost":null,"at":"2026-01-15T07:30:45-05:00"}"#,
        "\n",
        r#"{"end":{}}"#,
        "\n",
    );
    fs::write(&ledger_path, real_jsonl).expect("write real tokenprobe jsonl");

    let source = JsonlTokenSource::new(vec![ledger_path]);
    let rows = source.read_rows().expect("read real schema rows").rows;
    assert_eq!(rows.len(), 3);

    let expected_ts = parse_rfc3339_unix("2026-01-15T12:30:45Z").expect("valid rfc3339");
    assert_eq!(format_unix_rfc3339(expected_ts), "2026-01-15T12:30:45Z");
    assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00Z");

    assert_eq!(rows[0].call_id, "call-1");
    assert_eq!(rows[0].account, "unlabelled");
    assert_eq!(rows[0].model, "claude-sonnet-4");
    assert_eq!(rows[0].tokens, 190);
    assert_eq!(rows[0].cost_micros, Some(12_500));
    assert_eq!(rows[0].timestamp, expected_ts);

    assert_eq!(rows[1].call_id, "call-2");
    assert_eq!(rows[1].account, "work-acct");
    assert_eq!(rows[1].tokens, 300);
    assert_eq!(rows[1].cost_micros, Some(5_000));
    assert_eq!(rows[1].timestamp, expected_ts);

    assert_eq!(rows[2].call_id, "call-3");
    assert_eq!(rows[2].account, "direct-acct");
    assert_eq!(rows[2].tokens, 333);
    assert_eq!(rows[2].cost_micros, None);
    assert_eq!(rows[2].timestamp, expected_ts);
}

#[test]
fn parse_gh_runs_json_and_apply_ci_status_to_work_units() {
    let gh_json = gh_runs(&[
        ("aaaa1111", 1, "in_progress", ""),
        ("aaaa1111", 1, "completed", "failure"),
        ("aaaa1111", 1, "completed", "success"),
        ("bbbb2222", 1, "completed", "success"),
        ("cccc3333", 1, "completed", "timed_out"),
    ]);
    let ci_map = parse_gh_runs_json(&gh_json).expect("parse runs");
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
    let units = build_work_units_with_ci(&repo("acme/demo"), 3600, &commits, &ci_map)
        .expect("build with ci");
    assert_eq!(units.len(), 3);
    assert_eq!(units[0].judgement.ci_first_pass, Some(false));
    assert_eq!(units[1].judgement.ci_first_pass, Some(true));
    // A commit with no run has no observation.
    assert_eq!(units[2].judgement.ci_first_pass, None);
}

/// Output of `gh run list`, newest first, from the commit, the workflow, the
/// status and the conclusion of each run.
fn gh_runs(runs: &[(&str, u64, &str, &str)]) -> String {
    let runs: Vec<serde_json::Value> = runs
        .iter()
        .map(|(sha, workflow, status, conclusion)| {
            serde_json::json!({
                "headSha": sha,
                "workflowDatabaseId": workflow,
                "status": status,
                "conclusion": conclusion,
            })
        })
        .collect();
    serde_json::Value::from(runs).to_string()
}

#[test]
fn a_ci_result_is_of_the_newest_run_that_says_something_of_each_workflow() {
    let result = |runs: &[(&str, u64, &str, &str)]| {
        parse_gh_runs_json(&gh_runs(runs))
            .expect("parse runs")
            .get("aaaa1111")
            .copied()
    };
    // What is not a result of the code is no observation.
    for conclusion in [
        "cancelled",
        "skipped",
        "neutral",
        "stale",
        "action_required",
    ] {
        assert_eq!(
            result(&[("aaaa1111", 1, "completed", conclusion)]),
            None,
            "{conclusion}"
        );
    }
    // It does not hide an older result either.
    assert_eq!(
        result(&[
            ("aaaa1111", 1, "completed", "cancelled"),
            ("aaaa1111", 1, "completed", "failure"),
        ]),
        Some(false)
    );
    // The success of one workflow does not hide the failure of another.
    assert_eq!(
        result(&[
            ("aaaa1111", 1, "completed", "success"),
            ("aaaa1111", 2, "completed", "failure"),
        ]),
        Some(false)
    );
    // A success after a failure of the same workflow.
    assert_eq!(
        result(&[
            ("aaaa1111", 1, "completed", "success"),
            ("aaaa1111", 1, "completed", "failure"),
        ]),
        Some(true)
    );
}

#[test]
fn output_of_gh_that_cannot_be_read_is_an_error() {
    for broken in ["", "not json", "{}", r#"[{"headSha":"aaaa1111"}]"#] {
        match parse_gh_runs_json(broken) {
            Err(AppError::GitSource(message)) => {
                assert!(message.contains("gh run list"), "{broken:?}: {message}");
            }
            other => panic!("{broken:?} gave {other:?}"),
        }
    }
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
        r#"{"row":"call","call":"c-empty-path","account":{"id":"uuid-2","path":[]},"model":"claude-sonnet-4","tokens":{"input":1000,"output":100},"reported_cost":null,"at":"2026-01-15T12:01:00Z"}"#,
        "\n",
        r#"{"row":"call","call":"c-reported","account":{"id":"uuid-3","path":["ops"]},"model":"claude-sonnet-4-5-20250929","tokens":{"input":1000,"output":200},"reported_cost":"$0.05","at":"2026-01-15T12:02:00Z"}"#,
        "\n",
    );
    fs::write(&ledger_path, jsonl).expect("write jsonl");

    // Wrapped `{"models": {...}}` format, without the date of the model.
    let prices_wrapped = r#"{
        "models": {
            "claude-sonnet-4": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75},
            "claude-sonnet-4-5": {"input": 4.0, "output": 20.0, "cache_read": 0.4, "cache_write": 5.0}
        }
    }"#;
    fs::write(&prices_wrapped_path, prices_wrapped).expect("write wrapped prices");
    let table_wrapped = read_price_table(&prices_wrapped_path).expect("load wrapped prices");

    // Flat top-level `{"<model>": {...}}` format must parse identically.
    let prices_flat = r#"{
        "claude-sonnet-4": {"input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75},
        "claude-sonnet-4-5": {"input": 4.0, "output": 20.0, "cache_read": 0.4, "cache_write": 5.0}
    }"#;
    fs::write(&prices_flat_path, prices_flat).expect("write flat prices");
    let table_flat = read_price_table(&prices_flat_path).expect("load flat prices");
    assert_eq!(table_wrapped, table_flat);

    let source = JsonlTokenSource::new(vec![ledger_path]).with_prices(table_wrapped);
    let rows = source.read_rows().expect("read rows with prices").rows;
    assert_eq!(rows.len(), 3);

    // account.path joined with "/" takes priority over id; `claude-sonnet-4-5`, without the date, applies:
    // 1000*4.0 + 200*20.0 + 500*0.4 + 100*5.0 = 4000 + 4000 + 200 + 500 = 8700 micros.
    assert_eq!(rows[0].account, "work/feat");
    assert_eq!(rows[0].cost_micros, Some(8_700));

    // Empty path falls back to id; exact match `claude-sonnet-4` applies:
    // 1000*3.0 + 100*15.0 = 4500 micros.
    assert_eq!(rows[1].account, "uuid-2");
    assert_eq!(rows[1].cost_micros, Some(4_500));

    // A reported_cost ($0.05 = 50_000 micros) is preserved without price-table override.
    assert_eq!(rows[2].account, "ops");
    assert_eq!(rows[2].cost_micros, Some(50_000));
}

/// The cost of one call of `model-a` with these fields, priced with `prices`.
fn cost_of(fields: &str, prices: Option<&str>) -> Result<Option<u64>, AppError> {
    let tmp = TempDirGuard::new("cost");
    let ledger_path = tmp.path().join("rows.jsonl");
    let line = format!(r#"{{"call":"c1","model":"model-a","timestamp":1,{fields}}}"#);
    fs::write(&ledger_path, line).expect("write ledger");
    let mut source = JsonlTokenSource::new(vec![ledger_path]);
    if let Some(prices) = prices {
        source = source.with_prices(parse_price_table(prices).expect("valid prices"));
    }
    let mut rows = source.read_rows()?.rows;
    Ok(rows.remove(0).cost_micros)
}

#[test]
fn a_cost_is_the_written_one_then_the_priced_one_then_absent() {
    let prices = r#"{"model-a":{"input":2,"output":0,"cache_read":0,"cache_write":0}}"#;
    let tokens = r#""tokens":{"input":100}"#;
    let cases = [
        // Written, and `0` is a cost.
        (r#""cost_micros":0"#, Some(0), Some(0)),
        (r#""reported_cost":"0""#, Some(0), Some(0)),
        (
            r#""cost_micros":7,"cost_usd":1,"reported_cost":"2""#,
            Some(7),
            Some(7),
        ),
        // Not written.
        (r#""reported_cost":null"#, None, Some(200)),
        (r#""cost_micros":null,"cost_usd":null"#, None, Some(200)),
    ];
    for (cost, without_prices, with_prices) in cases {
        let fields = format!("{tokens},{cost}");
        assert_eq!(cost_of(&fields, None), Ok(without_prices), "{cost}");
        assert_eq!(cost_of(&fields, Some(prices)), Ok(with_prices), "{cost}");
    }
    // A model that is not in the table.
    let other = r#"{"model-b":{"input":2,"output":0,"cache_read":0,"cache_write":0}}"#;
    assert_eq!(cost_of(tokens, Some(other)), Ok(None));
}

#[test]
fn a_cost_that_cannot_be_read_is_an_error() {
    for cost in [
        r#""cost_micros":-1"#,
        r#""cost_micros":1.5"#,
        r#""cost_usd":-0.5"#,
        r#""reported_cost":"-1""#,
        r#""reported_cost":"NaN""#,
        r#""reported_cost":"unknown""#,
    ] {
        match cost_of(cost, None) {
            Err(AppError::TokenSource(message)) => {
                assert!(message.contains("on line 1 of"), "{cost}: {message}");
            }
            other => panic!("{cost} gave {other:?}"),
        }
    }
}

#[test]
fn a_priced_row_is_rounded_once_and_a_half_goes_up() {
    let prices = |rate: f64| {
        format!(
            r#"{{"model-a":{{"input":{rate},"output":{rate},"cache_read":0,"cache_write":0}}}}"#
        )
    };
    // 2.5 is halfway between an even and an odd number.
    assert_eq!(
        cost_of(r#""tokens":{"input":5}"#, Some(&prices(0.5))),
        Ok(Some(3))
    );
    // 0.4 + 0.4: rounding each kind of tokens would give 0.
    assert_eq!(
        cost_of(r#""tokens":{"input":1,"output":1}"#, Some(&prices(0.4))),
        Ok(Some(1))
    );
}

#[test]
fn cache_written_for_an_hour_has_its_own_price() {
    let five_minutes_only = r#"{"model-a":{"input":0,"output":0,"cache_read":0,"cache_write":1}}"#;
    let both =
        r#"{"model-a":{"input":0,"output":0,"cache_read":0,"cache_write":1,"cache_write_1h":2}}"#;
    let split =
        r#""tokens":{"cache_write":30,"cache_write_split":{"five_minutes":10,"one_hour":20}}"#;
    let no_split = r#""tokens":{"cache_write":30}"#;
    assert_eq!(cost_of(split, Some(both)), Ok(Some(50)));
    assert_eq!(cost_of(split, Some(five_minutes_only)), Ok(Some(30)));
    assert_eq!(cost_of(no_split, Some(both)), Ok(Some(30)));

    let too_many = r#""tokens":{"cache_write":30,"cache_write_split":{"one_hour":31}}"#;
    assert!(matches!(
        cost_of(too_many, Some(both)),
        Err(AppError::TokenSource(message)) if message.contains("on line 1 of")
    ));
}

#[test]
fn a_price_table_says_its_version_and_every_price() {
    let model = r#"{"input":1,"output":1,"cache_read":1,"cache_write":1}"#;
    let version_of = |json: &str| {
        parse_price_table(json)
            .expect("valid prices")
            .version()
            .map(ToString::to_string)
    };
    assert_eq!(
        version_of(&format!(
            r#"{{"version":"2026-01","models":{{"model-a":{model}}}}}"#
        ))
        .as_deref(),
        Some("2026-01")
    );
    assert_eq!(
        version_of(&format!(r#"{{"models":{{"model-a":{model}}}}}"#)),
        None
    );
    assert_eq!(version_of(&format!(r#"{{"model-a":{model}}}"#)), None);

    for missing_or_wrong in [
        r#"{"model-a":{"input":1,"output":1,"cache_read":1}}"#,
        r#"{"models":{"model-a":{"input":1,"output":1,"cache_read":1}}}"#,
        r#"{"model-a":{"input":-1,"output":1,"cache_read":1,"cache_write":1}}"#,
    ] {
        match parse_price_table(missing_or_wrong) {
            Err(AppError::TokenSource(message)) => {
                assert!(message.contains("`model-a`"), "{message}");
            }
            other => panic!("{missing_or_wrong} gave {other:?}"),
        }
    }
}

#[test]
fn a_call_that_is_in_the_ledgers_twice_is_an_error() {
    let tmp = TempDirGuard::new("same-call");
    let first = tmp.path().join("first.jsonl");
    let second = tmp.path().join("second.jsonl");
    let call = |id: &str| format!(r#"{{"call":"{id}","timestamp":1}}"#);
    let read = |a: &[String], b: &[String]| {
        fs::write(&first, a.join("\n")).expect("write first");
        fs::write(&second, b.join("\n")).expect("write second");
        JsonlTokenSource::new(vec![first.clone(), second.clone()]).read_rows()
    };

    let across = read(&[call("c1"), call("c2")], &[call("c2")]);
    let within = read(&[call("c1")], &[call("c2"), call("c2")]);
    for (result, places) in [
        (across, "line 2 of ledger 1 and line 1 of ledger 2"),
        (within, "line 1 of ledger 2 and line 2 of ledger 2"),
    ] {
        match result {
            Err(AppError::TokenSource(message)) => {
                assert!(message.contains("`c2`"), "{message}");
                assert!(message.contains(places), "{message}");
            }
            other => panic!("the same call gave {other:?}"),
        }
    }

    // Rows with no id are told apart by where they are.
    let no_id = [r#"{"timestamp":1}"#.to_string()];
    let rows = read(&no_id, &no_id).expect("rows with no id").rows;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].call_id, rows[1].call_id);
}

#[test]
fn the_snapshot_json_writes_what_is_absent_as_null() {
    let tmp = TempDirGuard::new("snapshot-v2");
    let ledger_path = tmp.path().join("rows.jsonl");
    let snapshot_path = tmp.path().join("public.json");
    let ledger = concat!(
        r#"{"call":"c1","account":"work/feat","model":"model-a","tokens":100,"cost_micros":1500,"explicit_work_unit":"acme/demo#1","timestamp":1200}"#,
        "\n",
        r#"{"call":"c2","account":"work/fix","model":"model-a","tokens":50,"explicit_work_unit":"acme/demo#1","timestamp":1300}"#,
        "\n",
        r##"{"call":"c3","account":"work/fix","model":"model-b","tokens":10,"tags":["#repo:acme/demo"],"timestamp":900000}"##,
        "\n",
    );
    fs::write(&ledger_path, ledger).expect("write ledger");
    let unit = |key: &str, started_at: u64, merged_at: Option<u64>, ci: Option<bool>| {
        new_work_unit(
            new_work_unit_id(repo("acme/demo"), key.to_string()).expect("valid id"),
            Vec::new(),
            started_at,
            merged_at,
            ci,
        )
    };
    let git_source = StubGitSource {
        units: vec![
            unit("acme/demo#1", 1_000, Some(2_000), Some(true)),
            unit("bbbb222", 3_000, None, None),
        ],
    };
    let facts = collect(
        false,
        &FixedClock(10_000),
        &git_source,
        &JsonlTokenSource::new(vec![ledger_path]),
    )
    .expect("collect");

    let mut store = JsonlEventStore::new(tmp.path().join("events.jsonl"));
    record_event(
        "evt-1".to_string(),
        ProcessEventKind::JigChange,
        "Change the tools".to_string(),
        repo("acme/demo"),
        &FixedClock(1_500),
        &mut store,
    )
    .expect("append event");
    let timeline =
        build_process_timeline(store.read_events().expect("read events")).expect("timeline");
    publish_snapshot(
        &select_repo(&facts, None).expect("one repository"),
        &timeline,
        &[repo("acme/demo")],
        &FixedClock(20_000),
        &mut FileSnapshotSink::new(&snapshot_path),
    )
    .expect("publish");

    let written = fs::read_to_string(&snapshot_path).expect("read snapshot");
    insta::assert_snapshot!(written, @r#"
    {
      "v": 2,
      "repo": "acme/demo",
      "generated_at": 20000,
      "prices_version": null,
      "work_unit_count": 2,
      "ci_observed_count": 1,
      "first_pass_count": 1,
      "rework_observed_count": 1,
      "rework_count": 0,
      "allocated_row_count": 2,
      "allocated_unpriced_rows": 1,
      "allocated_tokens": 150,
      "allocated_cost_micros": 1500,
      "unallocated_row_count": 1,
      "unallocated_unpriced_rows": 1,
      "unallocated_tokens": 10,
      "unallocated_cost_micros": null,
      "event_count": 1,
      "by_account": [
        {
          "account": "work/feat",
          "row_count": 1,
          "unpriced_rows": 0,
          "tokens": 100,
          "cost_micros": 1500
        },
        {
          "account": "work/fix",
          "row_count": 2,
          "unpriced_rows": 2,
          "tokens": 60,
          "cost_micros": null
        }
      ],
      "by_model": [
        {
          "model": "model-a",
          "row_count": 2,
          "unpriced_rows": 1,
          "tokens": 150,
          "cost_micros": 1500
        },
        {
          "model": "model-b",
          "row_count": 1,
          "unpriced_rows": 1,
          "tokens": 10,
          "cost_micros": null
        }
      ],
      "events": [
        {
          "timestamp": 1500,
          "kind": "jig_change",
          "title": "Change the tools"
        }
      ],
      "trials": [
        {
          "work_unit_key": "acme/demo#1",
          "merged_at": 2000,
          "lead_time_secs": 1000,
          "ci_first_pass": true,
          "had_rework": false,
          "rework_settled": true,
          "row_count": 2,
          "unpriced_rows": 1,
          "allocated_tokens": 150,
          "allocated_cost_micros": null
        },
        {
          "work_unit_key": "bbbb222",
          "merged_at": null,
          "lead_time_secs": null,
          "ci_first_pass": null,
          "had_rework": false,
          "rework_settled": false,
          "row_count": 0,
          "unpriced_rows": 0,
          "allocated_tokens": 0,
          "allocated_cost_micros": null
        }
      ]
    }
    "#);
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
        build_work_units_with_options(&repo("acme/demo"), 3_600, &commits, &empty_ci, false)
            .expect("build default");
    assert!(default_units[0].judgement.rework.is_none());

    // Enabled (rework_by_file_overlap = true): bbbb222 marks aaaa111 as reworked.
    let overlap_units =
        build_work_units_with_options(&repo("acme/demo"), 3_600, &commits, &empty_ci, true)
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
        new_work_unit_id(repo("acme/demo"), key.to_string()).expect("valid id"),
        vec![commit.to_string()],
        1000,
        Some(2000),
        None,
    )
}

fn read_ledger(lines: &[&str]) -> Result<Vec<UnattributedRow>, AppError> {
    let tmp = TempDirGuard::new("ledger");
    let ledger_path = tmp.path().join("rows.jsonl");
    fs::write(&ledger_path, lines.join("\n")).expect("write ledger");
    Ok(JsonlTokenSource::new(vec![ledger_path]).read_rows()?.rows)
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
        repos: names.iter().map(|name| repo(name)).collect(),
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

    let facts = collect(
        false,
        &FixedClock(0),
        &git_source,
        &JsonlTokenSource::new(vec![fixture]),
    )
    .expect("collect the fixture");

    let rows = &facts.ledger().rows;
    let placements: Vec<&Placement> = rows.iter().map(|row| &row.placement).collect();
    assert_eq!(
        placements,
        [
            &tagged("abc1234"),
            &tagged("acme/demo#42"),
            &tagged("acme/demo#43"),
            &tagged("acme/demo#42"),
            &unplaced(&[]),
        ]
    );
}

#[test]
fn issue_number_of_another_repo_is_not_taken_for_the_collected_one() {
    let tmp = TempDirGuard::new("other-repo");
    let ledger_path = tmp.path().join("rows.jsonl");
    let line = call_line(r##","tags":["#issue:42","#repo:other/x"]"##);
    fs::write(&ledger_path, &line).expect("write ledger");
    let source = JsonlTokenSource::new(vec![ledger_path]);

    let rows = source.read_rows().expect("read ledger").rows;
    assert_eq!(rows[0].marks, issue_42_in(&["other/x"]));

    let git_source = StubGitSource {
        units: vec![distant_unit("acme/demo#42")],
    };
    let facts = collect(false, &FixedClock(0), &git_source, &source).expect("collect");
    assert_eq!(facts.ledger().rows[0].placement, unplaced(&["other/x"]));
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
fn the_repository_a_person_says_comes_before_that_of_the_ledger() {
    let own = r##"{"tag":"#repo:other/x","from":[{"work":{}}]}"##;
    assert_eq!(
        marks_of(&format!(
            r##","tags":["#issue:42",{own},"#repo:acme/demo"]"##
        )),
        issue_42_in(&["acme/demo"])
    );
    assert_eq!(
        marks_of(&format!(r##","tags":["#issue:42",{own}]"##)),
        issue_42_in(&["other/x"])
    );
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
