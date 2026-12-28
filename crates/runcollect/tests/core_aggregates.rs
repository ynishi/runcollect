//! Integration tests for `runcollect-core` aggregates, public gate, and use cases.

use runcollect::app::{
    self, AppError, Clock, EventStore, GitSource, PricedRows, SnapshotSink, TokenSource,
};
use runcollect::domain::{
    AccountSummary, AttributedRow, AttributionLedger, ClearedSnapshot, CollectedFacts, CommitHash,
    DomainError, MatchedBy, ModelSummary, Placement, ProcessEvent, ProcessEventKind,
    PublicEventSummary, PublicSnapshot, PublicTrialSummary, RepoName, RepoView, RepoWork,
    ReviewRound, ReworkFact, RowTotals, RunchartLens, UnattributedRow, WorkMarks, WorkUnit,
    add_review_round, append_process_event, attribute_row_with_lookback, build_process_timeline,
    build_public_snapshot, clear_for_public, compute_lead_time, into_public_snapshot,
    is_rework_settled, lead_time_secs, new_attribution_ledger, new_collected_facts,
    new_process_event, new_process_timeline, new_repo_name, new_repo_work, new_work_unit,
    new_work_unit_id, record_rework, refine_work_unit_start_from_ledger, select_repo, total_rows,
};

fn repo(name: &str) -> RepoName {
    RepoName::parse(name).expect("valid name")
}

/// Marks that give the key of a work unit.
fn keyed(key: &str) -> WorkMarks {
    WorkMarks {
        key: Some(key.to_string()),
        ..WorkMarks::default()
    }
}

fn row(
    call_id: &str,
    tokens: u64,
    cost_micros: Option<u64>,
    marks: WorkMarks,
    timestamp: u64,
) -> UnattributedRow {
    UnattributedRow {
        call_id: call_id.to_string(),
        account: "team-a".to_string(),
        model: "model-a".to_string(),
        tokens,
        cost_micros,
        marks,
        timestamp,
    }
}

/// The units by repository, all with the fallback window `window_secs`.
fn works(units: &[WorkUnit], window_secs: u64) -> Vec<RepoWork> {
    let mut works: Vec<(RepoName, Vec<WorkUnit>)> = Vec::new();
    for unit in units {
        match works.iter_mut().find(|(repo, _)| *repo == unit.id.repo) {
            Some((_, units)) => units.push(unit.clone()),
            None => works.push((unit.id.repo.clone(), vec![unit.clone()])),
        }
    }
    works
        .into_iter()
        .map(|(repo, units)| new_repo_work(repo, 1_000, window_secs, units).expect("its units"))
        .collect()
}

/// The view of `name`, the only repository collected, with this work and these
/// rows.
fn view_of(name: &str, units: &[WorkUnit], ledger: AttributionLedger) -> RepoView {
    let facts = new_collected_facts(0, None, vec![repo(name)], true, units.to_vec(), ledger)
        .expect("facts that fit together");
    select_repo(&facts, None).expect("one repository")
}

/// Attribute `rows`, placing those that name no repository by time.
fn attribute_all_by_time(
    rows: Vec<UnattributedRow>,
    units: &[WorkUnit],
    window_secs: u64,
) -> AttributionLedger {
    let works = works(units, window_secs);
    let mut ledger = new_attribution_ledger();
    for row in rows {
        attribute_row_with_lookback(&mut ledger, row, &works, true);
    }
    ledger
}

fn totals_of(ledger: &AttributionLedger) -> RowTotals {
    total_rows(&ledger.rows.iter().collect::<Vec<_>>())
}

struct FixedClock(u64);

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        self.0
    }
}

struct MockGitSource {
    repos: Vec<RepoWork>,
}

impl GitSource for MockGitSource {
    fn read_repos(&self) -> Result<Vec<RepoWork>, AppError> {
        Ok(self.repos.clone())
    }
}

/// Makes its rows anew at each read, as a row can be used only once.
struct MockTokenSource(fn() -> Vec<UnattributedRow>);

impl TokenSource for MockTokenSource {
    fn read_rows(&self) -> Result<PricedRows, AppError> {
        Ok(PricedRows {
            prices_version: Some("prices-1".to_string()),
            rows: (self.0)(),
        })
    }
}

struct MemoryEventStore {
    events: Vec<ProcessEvent>,
}

impl EventStore for MemoryEventStore {
    fn read_events(&self) -> Result<Vec<ProcessEvent>, AppError> {
        Ok(self.events.clone())
    }

    fn append_event(&mut self, event: ProcessEvent) -> Result<(), AppError> {
        self.events.push(event);
        Ok(())
    }
}

struct MemorySnapshotSink {
    written: Vec<PublicSnapshot>,
}

impl SnapshotSink for MemorySnapshotSink {
    fn write(&mut self, snapshot: ClearedSnapshot) -> Result<(), AppError> {
        self.written.push(into_public_snapshot(snapshot));
        Ok(())
    }
}

#[test]
fn work_unit_lead_time_review_rounds_and_rework_window() {
    assert_eq!(
        new_repo_name("   "),
        Err(DomainError::EmptyField {
            field: "repo".to_string()
        })
    );
    assert_eq!(
        new_work_unit_id(repo("ynishi/runcollect"), String::new()),
        Err(DomainError::EmptyField {
            field: "key".to_string()
        })
    );

    let id = new_work_unit_id(repo("ynishi/runcollect"), "pr#10".to_string()).expect("valid id");
    let mut unmerged = new_work_unit(id.clone(), vec!["abc".to_string()], 1_000, None, None);
    assert_eq!(lead_time_secs(&unmerged), None);
    assert_eq!(
        record_rework(
            &mut unmerged,
            ReworkFact {
                rework_at: 1_200,
                reason: "hotfix".to_string(),
            },
            3_600,
        ),
        Err(DomainError::WorkUnitNotMerged)
    );

    let mut unit = new_work_unit(id, vec!["abc".to_string()], 1_000, Some(2_500), Some(true));
    assert_eq!(lead_time_secs(&unit), Some(1_500));
    assert_eq!(compute_lead_time(1_000, 2_500), 1_500);

    // Review rounds must start at 1 and increase monotonically.
    assert_eq!(
        add_review_round(
            &mut unit,
            ReviewRound {
                round: 2,
                findings: 1,
                fixed: true,
            },
        ),
        Err(DomainError::InvalidReviewRound {
            expected: 1,
            actual: 2,
        })
    );
    add_review_round(
        &mut unit,
        ReviewRound {
            round: 1,
            findings: 3,
            fixed: true,
        },
    )
    .expect("round 1 accepted");
    add_review_round(
        &mut unit,
        ReviewRound {
            round: 2,
            findings: 1,
            fixed: true,
        },
    )
    .expect("round 2 accepted");
    assert_eq!(unit.judgement.review_rounds.len(), 2);

    // Rework before merge is rejected.
    assert_eq!(
        record_rework(
            &mut unit,
            ReworkFact {
                rework_at: 2_499,
                reason: "before-merge".to_string(),
            },
            3_600,
        ),
        Err(DomainError::ReworkBeforeMerge {
            merged_at: 2_500,
            rework_at: 2_499,
        })
    );

    // Rework outside post-merge window is rejected.
    assert_eq!(
        record_rework(
            &mut unit,
            ReworkFact {
                rework_at: 6_101,
                reason: "too-late".to_string(),
            },
            3_600,
        ),
        Err(DomainError::ReworkOutsideWindow {
            merged_at: 2_500,
            rework_at: 6_101,
            window_secs: 3_600,
        })
    );

    // Rework right at the boundary (merged_at + window_secs) succeeds.
    record_rework(
        &mut unit,
        ReworkFact {
            rework_at: 6_100,
            reason: "regression-fix".to_string(),
        },
        3_600,
    )
    .expect("rework within window accepted");
    assert!(unit.judgement.rework.is_some());
}

#[test]
fn attribution_ledger_methods_and_conservation() {
    let units = [unit_of(
        "ynishi/runcollect",
        "pr#10",
        &["abc"],
        1_000,
        Some(2_000),
    )];
    let ledger = attribute_all_by_time(
        vec![
            row("c1", 1_000, Some(5_000), keyed("pr#10"), 500),
            row("c2", 600, Some(3_000), WorkMarks::default(), 1_500),
            row("c3", 400, Some(2_000), WorkMarks::default(), 8_000),
        ],
        &units,
        600,
    );

    assert_eq!(ledger.rows.len(), 3);
    assert_eq!(
        ledger.rows[0].placement,
        unit_in("ynishi/runcollect", "pr#10", MatchedBy::Mark)
    );
    assert_eq!(
        ledger.rows[1].placement,
        unit_in("ynishi/runcollect", "pr#10", MatchedBy::Time)
    );
    assert_eq!(ledger.rows[2].placement, unplaced(&[]));
    let whole = totals_of(&ledger);
    assert_eq!((whole.tokens, whole.cost_micros), (2_000, Some(10_000)));

    // Single-commit work unit (started_at == merged_at) matches untagged rows
    // within [commit_ts - fallback_window_secs, commit_ts].
    let single_units = [unit_of(
        "ynishi/runcollect",
        "abc1234",
        &["abc1234"],
        5_000,
        Some(5_000),
    )];
    let single_ledger = attribute_all_by_time(
        vec![
            row("c-before", 300, Some(900), WorkMarks::default(), 4_000),
            row("c-too-old", 200, Some(600), WorkMarks::default(), 2_000),
        ],
        &single_units,
        1_800,
    );
    assert_eq!(
        single_ledger.rows[0].placement,
        unit_in("ynishi/runcollect", "abc1234", MatchedBy::Time)
    );
    assert_eq!(single_ledger.rows[1].placement, unplaced(&[]));
    let whole = totals_of(&single_ledger);
    assert_eq!((whole.tokens, whole.cost_micros), (500, Some(1_500)));
}

#[test]
fn process_timeline_validation_and_ordering() {
    assert_eq!(
        new_process_event(
            "ev-1".to_string(),
            1_000,
            ProcessEventKind::ModelChange,
            "   ".to_string(),
            repo("ynishi/runcollect"),
        ),
        Err(DomainError::EmptyField {
            field: "title".to_string()
        })
    );

    let e1 = new_process_event(
        "ev-1".to_string(),
        1_000,
        ProcessEventKind::ModelChange,
        "Upgrade model".to_string(),
        repo("ynishi/runcollect"),
    )
    .expect("valid event");
    let e2 = new_process_event(
        "ev-2".to_string(),
        2_000,
        ProcessEventKind::JigChange,
        "Enable arch-lint".to_string(),
        repo("ynishi/runcollect"),
    )
    .expect("valid event");

    let mut timeline = new_process_timeline();
    append_process_event(&mut timeline, e2.clone()).expect("first event");
    assert_eq!(
        append_process_event(&mut timeline, e1.clone()),
        Err(DomainError::TimestampRegression {
            previous: 2_000,
            actual: 1_000,
        })
    );

    let sorted = build_process_timeline(vec![e2, e1]).expect("sorted timeline");
    assert_eq!(sorted.events[0].id, "ev-1");
    assert_eq!(sorted.events[1].id, "ev-2");
}

/// A snapshot of `name` with nothing in it.
fn empty_snapshot(name: &str) -> PublicSnapshot {
    PublicSnapshot {
        repo: repo(name),
        generated_at: 5_000,
        prices_version: None,
        work_unit_count: 0,
        ci_observed_count: 0,
        first_pass_count: 0,
        rework_observed_count: 0,
        rework_count: 0,
        allocated: RowTotals::default(),
        unallocated: RowTotals::default(),
        event_count: 0,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: Vec::new(),
        trials: Vec::new(),
    }
}

fn leak(field: &str, pattern: &str) -> Result<ClearedSnapshot, DomainError> {
    Err(DomainError::LeakDetected {
        field: field.to_string(),
        pattern: pattern.to_string(),
    })
}

/// A view of `name` with no work and no rows.
fn empty_view(name: &str) -> RepoView {
    view_of(name, &[], new_attribution_ledger())
}

#[test]
fn public_gate_rejects_leaks_and_disallowed_repos_and_publish_consumes_once() {
    let allowed = [repo("ynishi/runcollect")];

    let leak_home = empty_snapshot(concat!("/", "home/", "alice/secret-repo"));
    assert_eq!(
        clear_for_public(leak_home, &allowed),
        Err(DomainError::LeakDetected {
            field: "repo".to_string(),
            pattern: "/home/".to_string(),
        })
    );

    let leak_secret = empty_snapshot("ynishi/sk-12345");
    assert_eq!(clear_for_public(leak_secret, &allowed), leak("repo", "sk-"));

    let leak_event_title = PublicSnapshot {
        event_count: 1,
        events: vec![PublicEventSummary {
            timestamp: 4_000,
            kind: ProcessEventKind::ProcessChange,
            title: "Rotated ghp_secret123 key".to_string(),
        }],
        ..empty_snapshot("ynishi/runcollect")
    };
    assert_eq!(
        clear_for_public(leak_event_title, &allowed),
        leak("events.title", "ghp_")
    );

    let leak_account = PublicSnapshot {
        by_account: vec![AccountSummary {
            account: "acct-token=secret".to_string(),
            totals: RowTotals::default(),
        }],
        ..empty_snapshot("ynishi/runcollect")
    };
    assert_eq!(
        clear_for_public(leak_account, &allowed),
        leak("by_account.account", "token=")
    );

    let leak_model = PublicSnapshot {
        by_model: vec![ModelSummary {
            model: "sk-model-leak".to_string(),
            totals: RowTotals::default(),
        }],
        ..empty_snapshot("ynishi/runcollect")
    };
    assert_eq!(
        clear_for_public(leak_model, &allowed),
        leak("by_model.model", "sk-")
    );

    let leak_trial_key = PublicSnapshot {
        work_unit_count: 1,
        trials: vec![PublicTrialSummary {
            work_unit_key: concat!("/", "Users/", "dev/proj#1").to_string(),
            merged_at: Some(4_500),
            lead_time_secs: Some(100),
            ci_first_pass: Some(true),
            had_rework: false,
            rework_settled: true,
            row_count: 0,
            unpriced_rows: 0,
            allocated_tokens: 0,
            allocated_cost_micros: None,
        }],
        ..empty_snapshot("ynishi/runcollect")
    };
    assert_eq!(
        clear_for_public(leak_trial_key, &allowed),
        Err(DomainError::LeakDetected {
            field: "trials.work_unit_key".to_string(),
            pattern: "/Users/".to_string(),
        })
    );

    let private_repo = empty_snapshot("ynishi/private-internal");
    assert_eq!(
        clear_for_public(private_repo, &allowed),
        Err(DomainError::RepoNotAllowed {
            repo: repo("ynishi/private-internal"),
        })
    );

    let clock = FixedClock(7_777);
    let timeline = new_process_timeline();

    // Disallowed repo must not write anything to SnapshotSink.
    let mut blocked_sink = MemorySnapshotSink {
        written: Vec::new(),
    };
    let blocked = app::publish_snapshot(
        &empty_view("ynishi/private-internal"),
        &timeline,
        &allowed,
        &clock,
        &mut blocked_sink,
    );
    assert!(matches!(
        blocked,
        Err(AppError::Domain(DomainError::RepoNotAllowed { .. }))
    ));
    assert!(blocked_sink.written.is_empty());

    // Allowed repo clears the gate and consumes ClearedSnapshot exactly once.
    let mut ok_sink = MemorySnapshotSink {
        written: Vec::new(),
    };
    let published = app::publish_snapshot(
        &empty_view("ynishi/runcollect"),
        &timeline,
        &allowed,
        &clock,
        &mut ok_sink,
    )
    .expect("allowed snapshot published");
    assert_eq!(published.generated_at, 7_777);
    assert_eq!(ok_sink.written.len(), 1);
    assert_eq!(ok_sink.written[0], published);
}

#[test]
fn app_use_cases_collect_export_record_event_and_diagnose() {
    let mut wu = unit_of(
        "ynishi/runcollect",
        "pr#10",
        &["deadbeef"],
        1_000,
        Some(2_000),
    );
    add_review_round(
        &mut wu,
        ReviewRound {
            round: 1,
            findings: 2,
            fixed: true,
        },
    )
    .expect("round 1");

    let git = MockGitSource {
        repos: works(&[wu], 600),
    };
    let tokens = MockTokenSource(|| {
        vec![
            row("c-explicit", 1_200, Some(3_600), keyed("pr#10"), 900),
            row("c-window", 800, Some(2_400), WorkMarks::default(), 1_500),
            row(
                "c-unallocated",
                500,
                Some(1_500),
                WorkMarks::default(),
                9_999,
            ),
        ]
    });
    let collected =
        app::collect(true, &FixedClock(100_000), &git, &tokens).expect("collect succeeds");
    assert_eq!(collected.work_units().len(), 1);
    let view = select_repo(&collected, None).expect("one repository");

    let exported = app::export_runchart(&view);
    assert_eq!(exported.trials.len(), 1);
    assert_eq!(exported.trials[0].lead_time_secs, Some(1_000));
    assert_eq!(exported.trials[0].allocated_tokens, Some(2_000));
    assert_eq!(exported.trials[0].allocated_cost_micros, Some(6_000));
    let lenses: Vec<RunchartLens> = exported.judgements.iter().map(|j| j.lens).collect();
    assert_eq!(
        lenses,
        [
            RunchartLens::CiFirstPass { passed: true },
            RunchartLens::Reviews {
                round_count: 1,
                total_findings: 2
            },
            RunchartLens::NoRework { had_rework: false },
        ]
    );

    let report = app::diagnose_repo(&view);
    assert_eq!(report.total.row_count, 3);
    assert_eq!(report.allocated.row_count, 2);
    assert_eq!(report.unallocated.row_count, 1);
    assert_eq!(report.total.tokens, 2_500);
    assert_eq!(report.unallocated.tokens, 500);
    assert_eq!(report.unallocated_token_bps, 2_000);
    assert_eq!(report.total.cost_micros, Some(7_500));

    let clock = FixedClock(9_000);
    let mut store = MemoryEventStore { events: Vec::new() };
    let recorded = app::record_event(
        "ev-10".to_string(),
        ProcessEventKind::ProcessChange,
        "Adopt rsfx linear gate".to_string(),
        repo("ynishi/runcollect"),
        &clock,
        &mut store,
    )
    .expect("event recorded");
    assert_eq!(recorded.timestamp, 9_000);
    assert_eq!(store.events.len(), 1);
    assert_eq!(store.events[0], recorded);

    // Verify 4-view PublicSnapshot aggregation and deterministic sorting.
    let multi_ledger = attribute_all_by_time(
        vec![
            UnattributedRow {
                account: "zeta".to_string(),
                model: "model-b".to_string(),
                ..row("r1", 400, Some(1_200), keyed("pr#10"), 1_200)
            },
            UnattributedRow {
                account: "alpha".to_string(),
                model: "model-a".to_string(),
                ..row("r2", 600, Some(1_800), keyed("pr#10"), 1_300)
            },
        ],
        collected.work_units(),
        600,
    );
    let timeline = build_process_timeline(vec![recorded]).expect("timeline");
    let snap = build_public_snapshot(
        &view_of("ynishi/runcollect", collected.work_units(), multi_ledger),
        9_500,
        &timeline,
    );
    assert_eq!(snap.by_account.len(), 2);
    assert_eq!(snap.by_account[0].account, "alpha");
    assert_eq!(snap.by_account[0].totals.tokens, 600);
    assert_eq!(snap.by_account[1].account, "zeta");
    assert_eq!(snap.by_account[1].totals.tokens, 400);
    assert_eq!(snap.by_model.len(), 2);
    assert_eq!(snap.by_model[0].model, "model-a");
    assert_eq!(snap.by_model[1].model, "model-b");
    assert_eq!(snap.events.len(), 1);
    assert_eq!(snap.events[0].title, "Adopt rsfx linear gate");
    assert_eq!(snap.trials.len(), 1);
    assert_eq!(snap.trials[0].work_unit_key, "pr#10");
    assert_eq!(snap.trials[0].lead_time_secs, Some(1_000));
    assert_eq!(snap.trials[0].allocated_tokens, 1_000);
    assert_eq!(snap.trials[0].allocated_cost_micros, Some(3_000));
}

#[test]
fn lookback_attributes_to_nearest_subsequent_commit_and_refines_lead_time() {
    // Deliberately pass work units out of chronological order to verify nearest-end selection.
    let name = "ynishi/runcollect";
    let mut units = vec![
        unit_of(name, "c222222", &["c222222"], 5_000, Some(5_000)),
        unit_of(name, "c111111", &["c111111"], 2_000, Some(2_000)),
        unit_of(name, "pr#99", &["m1", "m2"], 8_000, Some(9_000)),
    ];

    let ledger = attribute_all_by_time(
        vec![
            // Before both c111111 (2_000) and c222222 (5_000); must pick nearest (c111111).
            row("call-1", 100, Some(300), WorkMarks::default(), 1_500),
            // Between c111111 (2_000) and c222222 (5_000); must pick c222222.
            row("call-2", 200, Some(600), WorkMarks::default(), 3_200),
            // Also belongs to c222222.
            row("call-3", 150, Some(450), WorkMarks::default(), 4_500),
            // Explicit tag after merge on c111111 must not break merged_at >= started_at.
            row("call-after", 50, Some(150), keyed("c111111"), 2_500),
        ],
        &units,
        14_400,
    );

    let placements: Vec<&Placement> = ledger.rows.iter().map(|row| &row.placement).collect();
    assert_eq!(
        placements,
        [
            &unit_in(name, "c111111", MatchedBy::Time),
            &unit_in(name, "c222222", MatchedBy::Time),
            &unit_in(name, "c222222", MatchedBy::Time),
            &unit_in(name, "c111111", MatchedBy::Mark),
        ]
    );
    let whole = totals_of(&ledger);
    assert_eq!((whole.tokens, whole.cost_micros), (500, Some(1_500)));

    refine_work_unit_start_from_ledger(&mut units, &ledger);

    // c222222 refined to earliest attributed row (3_200) -> lead_time = 1_800.
    assert_eq!(units[0].started_at, 3_200);
    assert_eq!(lead_time_secs(&units[0]), Some(1_800));
    // c111111 refined to 1_500 -> lead_time = 500.
    assert_eq!(units[1].started_at, 1_500);
    assert_eq!(lead_time_secs(&units[1]), Some(500));
    // Multi-commit pr#99 untouched.
    assert_eq!(units[2].started_at, 8_000);
    assert_eq!(lead_time_secs(&units[2]), Some(1_000));
}

fn unit_of(
    name: &str,
    key: &str,
    commits: &[&str],
    started_at: u64,
    merged_at: Option<u64>,
) -> WorkUnit {
    new_work_unit(
        new_work_unit_id(repo(name), key.to_string()).expect("valid id"),
        commits.iter().map(ToString::to_string).collect(),
        started_at,
        merged_at,
        Some(true),
    )
}

fn base_units() -> Vec<WorkUnit> {
    vec![
        unit_of(
            "acme/demo",
            "acme/demo#12",
            &["aaaa111", "bbbb222"],
            10_000,
            Some(20_000),
        ),
        unit_of("acme/demo", "cccc333", &["cccc333"], 30_000, Some(30_000)),
        unit_of("other/x", "other/x#12", &["9999999"], 50_000, Some(60_000)),
    ]
}

fn commits(hashes: &[&str]) -> Vec<CommitHash> {
    hashes
        .iter()
        .map(|hash| CommitHash::parse(hash).expect("valid hash"))
        .collect()
}

fn repos(names: &[&str]) -> Vec<RepoName> {
    names.iter().map(|name| repo(name)).collect()
}

fn commit_marks(hashes: &[&str]) -> WorkMarks {
    WorkMarks {
        commits: commits(hashes),
        ..WorkMarks::default()
    }
}

fn number_marks(names: &[&str], number: &str) -> WorkMarks {
    WorkMarks {
        repos: repos(names),
        numbers: vec![number.to_string()],
        ..WorkMarks::default()
    }
}

/// Where one row goes, with a window of 3600 seconds.
fn place(marks: WorkMarks, units: &[WorkUnit], timestamp: u64) -> Placement {
    let mut ledger = new_attribution_ledger();
    attribute_row_with_lookback(
        &mut ledger,
        row("c", 1, Some(1), marks, timestamp),
        &works(units, 3_600),
        false,
    );
    ledger.rows.remove(0).placement
}

fn unit_in(name: &str, key: &str, by: MatchedBy) -> Placement {
    Placement::Unit {
        unit: new_work_unit_id(repo(name), key.to_string()).expect("valid id"),
        by,
    }
}

/// A unit of `acme/demo`, by a mark.
fn tagged(key: &str) -> Placement {
    unit_in("acme/demo", key, MatchedBy::Mark)
}

/// A unit of `acme/demo`, by time.
fn by_time(key: &str) -> Placement {
    unit_in("acme/demo", key, MatchedBy::Time)
}

fn unplaced(names: &[&str]) -> Placement {
    Placement::Unplaced {
        repos: repos(names),
    }
}

#[test]
fn a_commit_mark_names_the_unit_that_holds_the_commit() {
    let units = base_units();
    for hash in [
        "aaaa111",
        "aaaa111000000000000000000000000000000000",
        "AAAA111",
        "bbbb2",
    ] {
        assert_eq!(
            place(commit_marks(&[hash]), &units, 1),
            tagged("acme/demo#12"),
            "{hash}"
        );
    }

    // A hash that two units hold decides nothing.
    let twins = [
        unit_of("acme/demo", "one", &["aaaa1112"], 10_000, Some(20_000)),
        unit_of("acme/demo", "two", &["aaaa1113"], 10_000, Some(20_000)),
    ];
    assert_eq!(place(commit_marks(&["aaaa111"]), &twins, 1), unplaced(&[]));

    // A hash that one unit holds is not narrowed by the repositories of the row.
    let elsewhere = WorkMarks {
        repos: repos(&["other/x"]),
        ..commit_marks(&["cccc333"])
    };
    assert_eq!(place(elsewhere, &units, 1), tagged("cccc333"));

    let empty = [unit_of("acme/demo", "none", &[""], 10_000, Some(20_000))];
    assert_eq!(place(commit_marks(&["aaaa111"]), &empty, 1), unplaced(&[]));
}

#[test]
fn a_number_counts_in_the_one_repository_the_row_names() {
    let units = base_units();
    assert_eq!(
        place(number_marks(&["Acme/Demo"], "12"), &units, 1),
        tagged("acme/demo#12")
    );
    assert_eq!(
        place(number_marks(&["Acme/Demo", "acme/demo"], "12"), &units, 1),
        tagged("acme/demo#12")
    );

    // Two repositories: the number is not used, and the time is narrowed to both.
    let mut with_third = base_units();
    with_third.push(unit_of(
        "third/y",
        "third/y#1",
        &["7777777"],
        50_000,
        Some(55_000),
    ));
    assert_eq!(
        place(
            number_marks(&["acme/demo", "other/x"], "12"),
            &with_third,
            52_000
        ),
        unit_in("other/x", "other/x#12", MatchedBy::Time)
    );

    // No repository: neither the number nor the time is used.
    assert_eq!(
        place(number_marks(&[], "12"), &units, 29_000),
        unplaced(&[])
    );
    assert_eq!(
        place(number_marks(&["acme/demo"], "5"), &units, 29_000),
        by_time("cccc333")
    );
    let not_collected = WorkMarks {
        repos: repos(&["third/z"]),
        ..WorkMarks::default()
    };
    assert_eq!(place(not_collected, &units, 29_000), unplaced(&["third/z"]));

    // A repository with no `origin` is named after its directory.
    let local = [unit_of(
        "demo",
        "demo#12",
        &["aaaa111"],
        10_000,
        Some(20_000),
    )];
    assert_eq!(
        place(number_marks(&["demo"], "12"), &local, 1),
        unit_in("demo", "demo#12", MatchedBy::Mark)
    );
}

#[test]
fn the_key_is_tried_before_the_commits_and_the_commits_before_the_numbers() {
    let units = base_units();
    let unknown_key = WorkMarks {
        key: Some("nothing".to_string()),
        ..commit_marks(&["aaaa111"])
    };
    assert_eq!(place(unknown_key, &units, 1), tagged("acme/demo#12"));

    let known_key = WorkMarks {
        key: Some("cccc333".to_string()),
        ..commit_marks(&["aaaa111"])
    };
    assert_eq!(place(known_key, &units, 1), tagged("cccc333"));

    let commit_and_number = WorkMarks {
        commits: commits(&["cccc333"]),
        ..number_marks(&["acme/demo"], "12")
    };
    assert_eq!(place(commit_and_number, &units, 1), tagged("cccc333"));
}

#[test]
fn of_several_marked_units_the_end_decides() {
    let units = base_units();
    let both = commit_marks(&["cccc333", "aaaa111"]);
    // Both end after the row: the nearer one.
    assert_eq!(place(both.clone(), &units, 1), tagged("acme/demo#12"));
    // One ends after the row.
    assert_eq!(place(both.clone(), &units, 25_000), tagged("cccc333"));
    // Both ended before the row: the later one.
    assert_eq!(place(both, &units, 40_000), tagged("cccc333"));

    // Equal ends: the first in the units, whatever the order of the marks.
    let equal = [
        unit_of("acme/demo", "first", &["aaaa111"], 100, Some(1_000)),
        unit_of("acme/demo", "second", &["bbbb222"], 100, Some(1_000)),
    ];
    for marks in [["aaaa111", "bbbb222"], ["bbbb222", "aaaa111"]] {
        for timestamp in [900, 2_000] {
            assert_eq!(
                place(commit_marks(&marks), &equal, timestamp),
                tagged("first")
            );
        }
    }

    // A unit that is not merged ends a window after its start.
    let open = [
        unit_of("acme/demo", "merged", &["eeee555"], 100, Some(5_000)),
        unit_of("acme/demo", "open", &["dddd444"], 100, None),
    ];
    assert_eq!(
        place(commit_marks(&["eeee555", "dddd444"]), &open, 200),
        tagged("open")
    );
}

#[test]
fn a_hash_or_a_repository_name_that_is_neither_is_not_read() {
    let too_long = "a".repeat(65);
    for hash in ["HEAD", "abc", too_long.as_str(), ""] {
        assert_eq!(CommitHash::parse(hash), None, "{hash}");
    }
    assert_eq!(RepoName::parse(""), None);
    assert_eq!(RepoName::parse("  "), None);
}

/// Units of two repositories that both have a commit `aaaa111` as their key.
fn colliding_units() -> [WorkUnit; 2] {
    [
        unit_of("acme/demo", "aaaa111", &["aaaa111"], 10_000, Some(20_000)),
        unit_of("acme/tools", "aaaa111", &["aaaa111"], 10_000, Some(20_000)),
    ]
}

#[test]
fn a_mark_that_matches_two_repositories_is_narrowed_by_the_ones_the_row_names() {
    let units = colliding_units();
    for marks in [commit_marks(&["aaaa111"]), keyed("aaaa111")] {
        // The row says which.
        let named = WorkMarks {
            repos: repos(&["Acme/Tools"]),
            ..marks.clone()
        };
        assert_eq!(
            place(named, &units, 1),
            unit_in("acme/tools", "aaaa111", MatchedBy::Mark)
        );
        // The row does not, or names both: the mark decides nothing.
        assert_eq!(place(marks.clone(), &units, 1), unplaced(&[]));
        let both = WorkMarks {
            repos: repos(&["acme/demo", "acme/tools"]),
            ..marks
        };
        assert_eq!(
            place(both, &units, 1),
            unplaced(&["acme/demo", "acme/tools"])
        );
    }

    // Two hashes, each of one unit, in two repositories.
    let units = base_units();
    let marks = commit_marks(&["aaaa111", "9999999"]);
    assert_eq!(place(marks, &units, 1), unplaced(&[]));
}

#[test]
fn a_rework_window_is_settled_only_after_its_last_second() {
    assert!(!is_rework_settled(Some(2_000), 1_000, 3_000));
    assert!(is_rework_settled(Some(2_000), 1_000, 3_001));
    assert!(!is_rework_settled(None, 1_000, 1_000_000));
}

#[test]
fn rework_found_in_an_open_window_is_shown_but_not_counted() {
    let mut unit = unit_of("acme/demo", "aaaa111", &["aaaa111"], 1_000, Some(2_000));
    record_rework(
        &mut unit,
        ReworkFact {
            rework_at: 2_500,
            reason: "fix".to_string(),
        },
        1_000,
    )
    .expect("rework in the window");
    let git = MockGitSource {
        repos: works(&[unit], 600),
    };
    let collect_at = |now: u64| {
        let facts = app::collect(false, &FixedClock(now), &git, &MockTokenSource(Vec::new))
            .expect("collect");
        let view = select_repo(&facts, None).expect("one repository");
        let has_lens = app::export_runchart(&view)
            .judgements
            .iter()
            .any(|judgement| matches!(judgement.lens, RunchartLens::NoRework { .. }));
        // The time of the snapshot does not matter, only that of the collection.
        let snap = build_public_snapshot(&view, 1_000_000, &new_process_timeline());
        (
            snap.trials[0].had_rework,
            snap.trials[0].rework_settled,
            snap.rework_observed_count,
            snap.rework_count,
            has_lens,
        )
    };
    assert_eq!(collect_at(3_000), (true, false, 0, 0, false));
    assert_eq!(collect_at(3_001), (true, true, 1, 1, true));
}

#[test]
fn a_cost_is_absent_when_no_row_or_not_every_row_has_one() {
    let units = [
        unit_of("acme/demo", "priced", &["aaaa111"], 1_000, Some(2_000)),
        unit_of("acme/demo", "partly", &["bbbb222"], 1_000, Some(2_000)),
        unit_of("acme/demo", "no-rows", &["cccc333"], 1_000, Some(2_000)),
        unit_of("acme/demo", "free", &["dddd444"], 1_000, Some(2_000)),
    ];
    let ledger = attribute_all_by_time(
        vec![
            row("c1", 10, Some(100), keyed("priced"), 1),
            row("c2", 20, Some(200), keyed("partly"), 1),
            row("c3", 30, None, keyed("partly"), 1),
            row("c4", 40, Some(0), keyed("free"), 1),
            row("c5", 50, None, WorkMarks::default(), 90_000),
        ],
        &units,
        600,
    );
    let whole = totals_of(&ledger);
    let view = view_of("acme/demo", &units, ledger);

    let trials: Vec<(Option<u64>, Option<u64>)> = app::export_runchart(&view)
        .trials
        .iter()
        .map(|trial| (trial.allocated_tokens, trial.allocated_cost_micros))
        .collect();
    assert_eq!(
        trials,
        [
            (Some(10), Some(100)),
            (Some(50), None),
            (None, None),
            (Some(40), Some(0)),
        ]
    );

    let snap = build_public_snapshot(&view, 1, &new_process_timeline());
    let shown: Vec<(u64, u64, Option<u64>)> = snap
        .trials
        .iter()
        .map(|t| (t.row_count, t.unpriced_rows, t.allocated_cost_micros))
        .collect();
    assert_eq!(
        shown,
        [
            (1, 0, Some(100)),
            (2, 1, None),
            (0, 0, None),
            (1, 0, Some(0))
        ]
    );

    // A sum is of the rows with a cost, and absent only when there is none.
    assert_eq!(
        snap.allocated,
        RowTotals {
            row_count: 4,
            unpriced_rows: 1,
            tokens: 100,
            cost_micros: Some(300),
        }
    );
    assert_eq!(
        snap.unallocated,
        RowTotals {
            row_count: 1,
            unpriced_rows: 1,
            tokens: 50,
            cost_micros: None,
        }
    );
    assert_eq!(whole.row_count, 5);
    assert_eq!(whole.unpriced_rows, 2);
    assert_eq!(whole.tokens, 150);
    assert_eq!(whole.cost_micros, Some(300));
    assert_eq!(snap.by_account[0].totals, whole);
    assert_eq!(snap.by_model[0].totals, whole);
}

#[test]
fn a_row_that_names_no_repository_is_placed_by_time_only_when_asked() {
    let git = MockGitSource {
        repos: works(&[unit_of("acme/demo", "one", &[], 1_000, Some(2_000))], 600),
    };
    let tokens = MockTokenSource(|| {
        vec![
            row("in-window", 1, None, WorkMarks::default(), 1_500),
            row("outside", 1, None, WorkMarks::default(), 90_000),
            row(
                "of-another",
                1,
                None,
                WorkMarks {
                    repos: vec![repo("other/x")],
                    ..WorkMarks::default()
                },
                1_500,
            ),
        ]
    });
    let shown = |untagged_by_time: bool| {
        let facts = app::collect(untagged_by_time, &FixedClock(1), &git, &tokens).expect("collect");
        let view = select_repo(&facts, None).expect("one repository");
        view.ledger()
            .rows
            .iter()
            .map(|row| (row.call_id.clone(), row.placement.clone()))
            .collect::<Vec<_>>()
    };
    assert!(shown(false).is_empty());
    assert_eq!(
        shown(true),
        [
            ("in-window".to_string(), by_time("one")),
            ("outside".to_string(), unplaced(&[])),
        ]
    );

    // It cannot be asked for over two repositories.
    let two = MockGitSource {
        repos: works(&colliding_units(), 600),
    };
    assert_eq!(
        app::collect(true, &FixedClock(1), &two, &tokens),
        Err(AppError::Domain(DomainError::UntaggedByTimeNeedsOneRepo))
    );
}

/// Marks that name only repositories.
fn repo_marks(names: &[&str]) -> WorkMarks {
    WorkMarks {
        repos: repos(names),
        ..WorkMarks::default()
    }
}

fn demo_work() -> RepoWork {
    demo_work_as("acme/demo")
}

/// [`demo_work`] under another spelling of its name.
fn demo_work_as(name: &str) -> RepoWork {
    new_repo_work(
        repo(name),
        1_000,
        600,
        vec![
            unit_of("acme/demo", "aaaa111", &["aaaa111"], 2_000, Some(2_000)),
            unit_of("acme/demo", "acme/demo#7", &["bbbb222"], 5_000, Some(6_000)),
        ],
    )
    .expect("its units")
}

fn tools_work() -> RepoWork {
    new_repo_work(
        repo("acme/tools"),
        500_000,
        60,
        vec![
            unit_of("acme/tools", "aaaa111", &["aaaa111"], 2_000, Some(2_000)),
            unit_of("acme/tools", "acme/tools#7", &["cccc333"], 5_000, None),
        ],
    )
    .expect("its units")
}

/// The rows of `acme/demo`, by a mark, by time, and unplaced.
fn demo_rows() -> Vec<UnattributedRow> {
    vec![
        row(
            "demo-commit",
            1,
            Some(10),
            WorkMarks {
                commits: commits(&["aaaa111"]),
                ..repo_marks(&["acme/demo"])
            },
            1_700,
        ),
        row(
            "demo-number",
            2,
            None,
            number_marks(&["Acme/Demo"], "7"),
            5_500,
        ),
        row("demo-time", 4, Some(30), repo_marks(&["acme/demo"]), 1_500),
        row("demo-none", 8, Some(40), repo_marks(&["acme/demo"]), 90_000),
    ]
}

fn tools_rows() -> Vec<UnattributedRow> {
    vec![
        row(
            "tools-commit",
            16,
            Some(50),
            WorkMarks {
                commits: commits(&["aaaa111"]),
                ..repo_marks(&["acme/tools"])
            },
            1_990,
        ),
        row("tools-time", 32, None, repo_marks(&["acme/tools"]), 5_010),
        row("tools-none", 64, None, repo_marks(&["acme/tools"]), 90_000),
    ]
}

/// Rows that are for neither repository alone.
fn other_rows() -> Vec<UnattributedRow> {
    vec![
        row("names-none", 128, Some(60), WorkMarks::default(), 1_500),
        row(
            "names-both",
            256,
            Some(70),
            repo_marks(&["acme/demo", "acme/tools"]),
            90_000,
        ),
        row(
            "names-uncollected",
            512,
            None,
            repo_marks(&["other/x"]),
            1_500,
        ),
    ]
}

fn all_rows() -> Vec<UnattributedRow> {
    let mut rows = tools_rows();
    rows.extend(other_rows());
    rows.extend(demo_rows());
    rows
}

fn collect_works(repos: Vec<RepoWork>, rows: fn() -> Vec<UnattributedRow>) -> CollectedFacts {
    app::collect(
        false,
        &FixedClock(100_000),
        &MockGitSource { repos },
        &MockTokenSource(rows),
    )
    .expect("collect")
}

#[test]
fn a_repository_of_a_joint_collection_is_the_same_as_collected_alone() {
    let joint = collect_works(vec![demo_work(), tools_work()], all_rows);
    let demo = collect_works(vec![demo_work()], demo_rows);
    let tools = collect_works(vec![tools_work()], tools_rows);

    let demo_view = select_repo(&joint, Some(&repo("Acme/Demo"))).expect("collected");
    assert_eq!(demo_view, select_repo(&demo, None).expect("one"));
    assert_eq!(demo_view.ledger().rows.len(), 4);
    let tools_view = select_repo(&joint, Some(&repo("acme/tools"))).expect("collected");
    assert_eq!(tools_view, select_repo(&tools, None).expect("one"));
    assert_eq!(tools_view.ledger().rows.len(), 3);

    // The windows are those of each repository.
    assert!(demo_view.work_units()[0].judgement.rework_settled);
    assert!(!tools_view.work_units()[0].judgement.rework_settled);
}

#[test]
fn a_repository_has_to_be_chosen_among_several_and_be_collected() {
    let joint = collect_works(vec![demo_work(), tools_work()], all_rows);
    let collected = repos(&["acme/demo", "acme/tools"]);
    assert_eq!(
        select_repo(&joint, None),
        Err(DomainError::RepoNotChosen {
            collected: collected.clone()
        })
    );
    assert_eq!(
        select_repo(&joint, Some(&repo("other/x"))),
        Err(DomainError::RepoNotCollected {
            repo: repo("other/x"),
            collected,
        })
    );

    let twice = MockGitSource {
        repos: vec![demo_work(), demo_work_as("ACME/demo")],
    };
    assert_eq!(
        app::collect(false, &FixedClock(1), &twice, &MockTokenSource(Vec::new)),
        Err(AppError::Domain(DomainError::DuplicateRepo {
            repo: repo("ACME/demo")
        }))
    );
}

#[test]
fn a_snapshot_has_nothing_of_another_repository() {
    let joint = collect_works(vec![demo_work(), tools_work()], all_rows);
    let event = |id: &str, name: &str| {
        new_process_event(
            id.to_string(),
            1_000,
            ProcessEventKind::JigChange,
            format!("Change of {id}"),
            repo(name),
        )
        .expect("valid event")
    };
    let timeline = build_process_timeline(vec![
        event("demo", "Acme/Demo"),
        event("tools", "acme/tools"),
    ])
    .expect("timeline");
    let view = select_repo(&joint, Some(&repo("acme/demo"))).expect("collected");
    let snap = build_public_snapshot(&view, 1, &timeline);

    assert_eq!(snap.work_unit_count, 2);
    assert_eq!(snap.trials.len(), 2);
    assert_eq!(snap.event_count, 1);
    assert_eq!(snap.events.len(), 1);
    assert_eq!(snap.events[0].title, "Change of demo");
    // The tokens are powers of two, so the sums say which rows are in them.
    assert_eq!(snap.allocated.tokens, 1 + 2 + 4);
    assert_eq!(snap.unallocated.tokens, 8);
    assert_eq!(snap.by_account[0].totals.tokens, 15);
    assert_eq!(snap.by_model[0].totals.row_count, 4);
    assert_eq!(snap.prices_version.as_deref(), Some("prices-1"));
}

#[test]
fn the_overall_report_has_every_row_once() {
    let joint = collect_works(vec![demo_work(), tools_work()], all_rows);
    let report = app::diagnose(&joint);

    let mut parts: Vec<&RowTotals> = report.repos.iter().map(|r| &r.report.total).collect();
    parts.extend([
        &report.names_none,
        &report.names_several,
        &report.names_uncollected,
    ]);
    let rows: Vec<u64> = parts.iter().map(|part| part.row_count).collect();
    assert_eq!(rows, [4, 3, 1, 1, 1]);
    let whole = &report.overall.total;
    assert_eq!(whole.row_count, all_rows().len() as u64);
    assert_eq!(whole.row_count, rows.iter().sum::<u64>());
    assert_eq!(whole.tokens, 1_023);
    assert_eq!(whole.tokens, parts.iter().map(|p| p.tokens).sum::<u64>());
    assert_eq!(
        whole.unpriced_rows,
        parts.iter().map(|p| p.unpriced_rows).sum::<u64>()
    );
    assert_eq!(
        whole.cost_micros,
        Some(parts.iter().filter_map(|p| p.cost_micros).sum::<u64>())
    );

    let ids: Vec<&str> = joint
        .ledger()
        .rows
        .iter()
        .map(|row: &AttributedRow| row.call_id.as_str())
        .collect();
    let given: Vec<String> = all_rows().into_iter().map(|row| row.call_id).collect();
    assert_eq!(ids, given);
}
