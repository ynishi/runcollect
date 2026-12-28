//! Integration tests for `runcollect-core` aggregates, public gate, and use cases.

use runcollect::app::{self, AppError, Clock, EventStore, GitSource, SnapshotSink, TokenSource};
use runcollect::domain::{
    AccountSummary, AttributionMethod, ClearedSnapshot, CommitHash, DomainError, ModelSummary,
    ProcessEvent, ProcessEventKind, PublicEventSummary, PublicSnapshot, PublicTrialSummary,
    RepoName, ReviewRound, ReworkFact, UnattributedRow, WorkMarks, WorkUnit, add_review_round,
    append_process_event, attribute_row_with_lookback, build_process_timeline,
    build_public_snapshot, check_conservation, clear_for_public, compute_lead_time,
    into_public_snapshot, lead_time_secs, new_attribution_ledger, new_process_event,
    new_process_timeline, new_work_unit, new_work_unit_id, record_rework,
    refine_work_unit_start_from_ledger,
};

/// Marks that give the key of a work unit.
fn keyed(key: &str) -> WorkMarks {
    WorkMarks {
        key: Some(key.to_string()),
        ..WorkMarks::default()
    }
}

struct FixedClock(u64);

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        self.0
    }
}

struct MockGitSource {
    units: Vec<WorkUnit>,
}

impl GitSource for MockGitSource {
    fn read_work_units(&self) -> Result<Vec<WorkUnit>, AppError> {
        Ok(self.units.clone())
    }
}

struct MockTokenSource;

impl TokenSource for MockTokenSource {
    fn read_rows(&self) -> Result<Vec<UnattributedRow>, AppError> {
        Ok(vec![
            UnattributedRow {
                call_id: "c-explicit".to_string(),
                account: "team-a".to_string(),
                model: "claude-sonnet".to_string(),
                tokens: 1_200,
                cost_micros: 3_600,
                marks: keyed("pr#10"),
                timestamp: 900,
            },
            UnattributedRow {
                call_id: "c-window".to_string(),
                account: "team-a".to_string(),
                model: "claude-sonnet".to_string(),
                tokens: 800,
                cost_micros: 2_400,
                marks: WorkMarks::default(),
                timestamp: 1_500,
            },
            UnattributedRow {
                call_id: "c-unallocated".to_string(),
                account: "team-a".to_string(),
                model: "claude-sonnet".to_string(),
                tokens: 500,
                cost_micros: 1_500,
                marks: WorkMarks::default(),
                timestamp: 9_999,
            },
        ])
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
        new_work_unit_id("   ".to_string(), "pr#1".to_string()),
        Err(DomainError::EmptyField {
            field: "repo".to_string()
        })
    );
    assert_eq!(
        new_work_unit_id("ynishi/runcollect".to_string(), String::new()),
        Err(DomainError::EmptyField {
            field: "key".to_string()
        })
    );

    let id =
        new_work_unit_id("ynishi/runcollect".to_string(), "pr#10".to_string()).expect("valid id");
    let mut unmerged = new_work_unit(id.clone(), vec!["abc".to_string()], 1_000, None, true);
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

    let mut unit = new_work_unit(id, vec!["abc".to_string()], 1_000, Some(2_500), true);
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
    let id =
        new_work_unit_id("ynishi/runcollect".to_string(), "pr#10".to_string()).expect("valid id");
    let units = vec![new_work_unit(
        id,
        vec!["abc".to_string()],
        1_000,
        Some(2_000),
        true,
    )];

    let mut ledger = new_attribution_ledger();
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "c1".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 1_000,
            cost_micros: 5_000,
            marks: keyed("pr#10"),
            timestamp: 500,
        },
        &units,
        600,
        600,
    );
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "c2".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 600,
            cost_micros: 3_000,
            marks: WorkMarks::default(),
            timestamp: 1_500,
        },
        &units,
        600,
        600,
    );
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "c3".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 400,
            cost_micros: 2_000,
            marks: WorkMarks::default(),
            timestamp: 8_000,
        },
        &units,
        600,
        600,
    );

    assert_eq!(ledger.rows.len(), 3);
    assert_eq!(ledger.rows[0].method, AttributionMethod::ExplicitTag);
    assert_eq!(ledger.rows[1].method, AttributionMethod::TimeWindowFallback);
    assert_eq!(ledger.rows[2].method, AttributionMethod::Unallocated);
    assert_eq!(ledger.allocated_tokens, 1_600);
    assert_eq!(ledger.unallocated_tokens, 400);
    assert_eq!(ledger.allocated_cost_micros, 8_000);
    assert_eq!(ledger.unallocated_cost_micros, 2_000);
    assert!(check_conservation(&ledger, 2_000, 10_000));

    // Single-commit work unit (started_at == merged_at) matches untagged rows
    // within [commit_ts - fallback_window_secs, commit_ts].
    let single_id =
        new_work_unit_id("ynishi/runcollect".to_string(), "abc1234".to_string()).expect("valid id");
    let single_units = vec![new_work_unit(
        single_id,
        vec!["abc1234".to_string()],
        5_000,
        Some(5_000),
        true,
    )];
    let mut single_ledger = new_attribution_ledger();
    attribute_row_with_lookback(
        &mut single_ledger,
        UnattributedRow {
            call_id: "c-before".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 300,
            cost_micros: 900,
            marks: WorkMarks::default(),
            timestamp: 4_000,
        },
        &single_units,
        1_800,
        1_800,
    );
    attribute_row_with_lookback(
        &mut single_ledger,
        UnattributedRow {
            call_id: "c-too-old".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 200,
            cost_micros: 600,
            marks: WorkMarks::default(),
            timestamp: 2_000,
        },
        &single_units,
        1_800,
        1_800,
    );
    assert_eq!(
        single_ledger.rows[0].method,
        AttributionMethod::TimeWindowFallback
    );
    assert_eq!(
        single_ledger.rows[0].work_unit_key.as_deref(),
        Some("abc1234")
    );
    assert_eq!(single_ledger.rows[1].method, AttributionMethod::Unallocated);
    assert!(check_conservation(&single_ledger, 500, 1_500));
}

#[test]
fn process_timeline_validation_and_ordering() {
    assert_eq!(
        new_process_event(
            "ev-1".to_string(),
            1_000,
            ProcessEventKind::ModelChange,
            "   ".to_string(),
            "ynishi/runcollect".to_string(),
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
        "ynishi/runcollect".to_string(),
    )
    .expect("valid event");
    let e2 = new_process_event(
        "ev-2".to_string(),
        2_000,
        ProcessEventKind::JigChange,
        "Enable arch-lint".to_string(),
        "ynishi/runcollect".to_string(),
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

#[test]
fn public_gate_rejects_leaks_and_disallowed_repos_and_publish_consumes_once() {
    let allowed = vec!["ynishi/runcollect".to_string()];

    let leak_home = PublicSnapshot {
        repo: concat!("/", "home/", "alice/secret-repo").to_string(),
        generated_at: 5_000,
        work_unit_count: 1,
        first_pass_count: 1,
        rework_count: 0,
        allocated_tokens: 100,
        unallocated_tokens: 0,
        allocated_cost_micros: 500,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: Vec::new(),
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(leak_home, &allowed),
        Err(DomainError::LeakDetected {
            field: "repo".to_string(),
            pattern: "/home/".to_string(),
        })
    );

    let leak_secret = PublicSnapshot {
        repo: "ynishi/sk-12345".to_string(),
        generated_at: 5_000,
        work_unit_count: 1,
        first_pass_count: 1,
        rework_count: 0,
        allocated_tokens: 100,
        unallocated_tokens: 0,
        allocated_cost_micros: 500,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: Vec::new(),
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(leak_secret, &allowed),
        Err(DomainError::LeakDetected {
            field: "repo".to_string(),
            pattern: "sk-".to_string(),
        })
    );

    let leak_event_title = PublicSnapshot {
        repo: "ynishi/runcollect".to_string(),
        generated_at: 5_000,
        work_unit_count: 0,
        first_pass_count: 0,
        rework_count: 0,
        allocated_tokens: 0,
        unallocated_tokens: 0,
        allocated_cost_micros: 0,
        unallocated_cost_micros: 0,
        event_count: 1,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: vec![PublicEventSummary {
            timestamp: 4_000,
            kind: ProcessEventKind::ProcessChange,
            title: "Rotated ghp_secret123 key".to_string(),
        }],
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(leak_event_title, &allowed),
        Err(DomainError::LeakDetected {
            field: "events.title".to_string(),
            pattern: "ghp_".to_string(),
        })
    );

    let leak_account = PublicSnapshot {
        repo: "ynishi/runcollect".to_string(),
        generated_at: 5_000,
        work_unit_count: 0,
        first_pass_count: 0,
        rework_count: 0,
        allocated_tokens: 0,
        unallocated_tokens: 0,
        allocated_cost_micros: 0,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: vec![AccountSummary {
            account: "acct-token=secret".to_string(),
            row_count: 1,
            tokens: 10,
            cost_micros: 50,
        }],
        by_model: Vec::new(),
        events: Vec::new(),
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(leak_account, &allowed),
        Err(DomainError::LeakDetected {
            field: "by_account.account".to_string(),
            pattern: "token=".to_string(),
        })
    );

    let leak_model = PublicSnapshot {
        repo: "ynishi/runcollect".to_string(),
        generated_at: 5_000,
        work_unit_count: 0,
        first_pass_count: 0,
        rework_count: 0,
        allocated_tokens: 0,
        unallocated_tokens: 0,
        allocated_cost_micros: 0,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: Vec::new(),
        by_model: vec![ModelSummary {
            model: "sk-model-leak".to_string(),
            row_count: 1,
            tokens: 10,
            cost_micros: 50,
        }],
        events: Vec::new(),
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(leak_model, &allowed),
        Err(DomainError::LeakDetected {
            field: "by_model.model".to_string(),
            pattern: "sk-".to_string(),
        })
    );

    let leak_trial_key = PublicSnapshot {
        repo: "ynishi/runcollect".to_string(),
        generated_at: 5_000,
        work_unit_count: 1,
        first_pass_count: 1,
        rework_count: 0,
        allocated_tokens: 0,
        unallocated_tokens: 0,
        allocated_cost_micros: 0,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: Vec::new(),
        trials: vec![PublicTrialSummary {
            work_unit_key: concat!("/", "Users/", "dev/proj#1").to_string(),
            merged_at: Some(4_500),
            lead_time_secs: 100,
            ci_first_pass: true,
            had_rework: false,
            allocated_tokens: 0,
            allocated_cost_micros: 0,
        }],
    };
    assert_eq!(
        clear_for_public(leak_trial_key, &allowed),
        Err(DomainError::LeakDetected {
            field: "trials.work_unit_key".to_string(),
            pattern: "/Users/".to_string(),
        })
    );

    let private_repo = PublicSnapshot {
        repo: "ynishi/private-internal".to_string(),
        generated_at: 5_000,
        work_unit_count: 1,
        first_pass_count: 1,
        rework_count: 0,
        allocated_tokens: 100,
        unallocated_tokens: 0,
        allocated_cost_micros: 500,
        unallocated_cost_micros: 0,
        event_count: 0,
        by_account: Vec::new(),
        by_model: Vec::new(),
        events: Vec::new(),
        trials: Vec::new(),
    };
    assert_eq!(
        clear_for_public(private_repo, &allowed),
        Err(DomainError::RepoNotAllowed {
            repo: "ynishi/private-internal".to_string(),
        })
    );

    let clock = FixedClock(7_777);
    let ledger = new_attribution_ledger();
    let timeline = new_process_timeline();

    // Disallowed repo must not write anything to SnapshotSink.
    let mut blocked_sink = MemorySnapshotSink {
        written: Vec::new(),
    };
    let blocked = app::publish_snapshot(
        "ynishi/private-internal".to_string(),
        &[],
        &ledger,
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
        "ynishi/runcollect".to_string(),
        &[],
        &ledger,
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
    let id =
        new_work_unit_id("ynishi/runcollect".to_string(), "pr#10".to_string()).expect("valid id");
    let mut wu = new_work_unit(id, vec!["deadbeef".to_string()], 1_000, Some(2_000), true);
    add_review_round(
        &mut wu,
        ReviewRound {
            round: 1,
            findings: 2,
            fixed: true,
        },
    )
    .expect("round 1");

    let git = MockGitSource { units: vec![wu] };
    let tokens = MockTokenSource;
    let collected = app::collect(600, &git, &tokens).expect("collect succeeds");
    assert_eq!(collected.work_units.len(), 1);
    assert_eq!(collected.ledger.allocated_tokens, 2_000);
    assert_eq!(collected.ledger.unallocated_tokens, 500);
    assert!(check_conservation(&collected.ledger, 2_500, 7_500));

    let exported = app::export_runchart(&collected.work_units, &collected.ledger);
    assert_eq!(exported.trials.len(), 1);
    assert_eq!(exported.trials[0].lead_time_secs, Some(1_000));
    assert_eq!(exported.trials[0].allocated_tokens, 2_000);
    assert_eq!(exported.trials[0].allocated_cost_micros, 6_000);
    assert_eq!(exported.judgements.len(), 1);
    assert!(exported.judgements[0].ci_first_pass);
    assert_eq!(exported.judgements[0].review_round_count, 1);
    assert_eq!(exported.judgements[0].total_findings, 2);
    assert!(!exported.judgements[0].had_rework);

    let report = app::diagnose(&collected.ledger);
    assert_eq!(report.total_rows, 3);
    assert_eq!(report.allocated_rows, 2);
    assert_eq!(report.unallocated_rows, 1);
    assert_eq!(report.total_tokens, 2_500);
    assert_eq!(report.unallocated_tokens, 500);
    assert_eq!(report.unallocated_token_bps, 2_000);
    assert_eq!(report.total_cost_micros, 7_500);
    assert!(report.conservation_ok);

    let clock = FixedClock(9_000);
    let mut store = MemoryEventStore { events: Vec::new() };
    let recorded = app::record_event(
        "ev-10".to_string(),
        ProcessEventKind::ProcessChange,
        "Adopt rsfx linear gate".to_string(),
        "ynishi/runcollect".to_string(),
        &clock,
        &mut store,
    )
    .expect("event recorded");
    assert_eq!(recorded.timestamp, 9_000);
    assert_eq!(store.events.len(), 1);
    assert_eq!(store.events[0], recorded);

    // Verify 4-view PublicSnapshot aggregation and deterministic sorting.
    let mut multi_ledger = new_attribution_ledger();
    attribute_row_with_lookback(
        &mut multi_ledger,
        UnattributedRow {
            call_id: "r1".to_string(),
            account: "zeta".to_string(),
            model: "model-b".to_string(),
            tokens: 400,
            cost_micros: 1_200,
            marks: keyed("pr#10"),
            timestamp: 1_200,
        },
        &collected.work_units,
        600,
        600,
    );
    attribute_row_with_lookback(
        &mut multi_ledger,
        UnattributedRow {
            call_id: "r2".to_string(),
            account: "alpha".to_string(),
            model: "model-a".to_string(),
            tokens: 600,
            cost_micros: 1_800,
            marks: keyed("pr#10"),
            timestamp: 1_300,
        },
        &collected.work_units,
        600,
        600,
    );
    let timeline = build_process_timeline(vec![recorded]).expect("timeline");
    let snap = build_public_snapshot(
        "ynishi/runcollect".to_string(),
        9_500,
        &collected.work_units,
        &multi_ledger,
        &timeline,
    );
    assert_eq!(snap.by_account.len(), 2);
    assert_eq!(snap.by_account[0].account, "alpha");
    assert_eq!(snap.by_account[0].tokens, 600);
    assert_eq!(snap.by_account[1].account, "zeta");
    assert_eq!(snap.by_account[1].tokens, 400);
    assert_eq!(snap.by_model.len(), 2);
    assert_eq!(snap.by_model[0].model, "model-a");
    assert_eq!(snap.by_model[1].model, "model-b");
    assert_eq!(snap.events.len(), 1);
    assert_eq!(snap.events[0].title, "Adopt rsfx linear gate");
    assert_eq!(snap.trials.len(), 1);
    assert_eq!(snap.trials[0].work_unit_key, "pr#10");
    assert_eq!(snap.trials[0].lead_time_secs, 1_000);
    assert_eq!(snap.trials[0].allocated_tokens, 1_000);
    assert_eq!(snap.trials[0].allocated_cost_micros, 3_000);
}

#[test]
fn lookback_attributes_to_nearest_subsequent_commit_and_refines_lead_time() {
    let id1 =
        new_work_unit_id("ynishi/runcollect".to_string(), "c111111".to_string()).expect("valid id");
    let id2 =
        new_work_unit_id("ynishi/runcollect".to_string(), "c222222".to_string()).expect("valid id");
    let id_multi =
        new_work_unit_id("ynishi/runcollect".to_string(), "pr#99".to_string()).expect("valid id");

    // Deliberately pass work units out of chronological order to verify nearest-end selection.
    let mut units = vec![
        new_work_unit(id2, vec!["c222222".to_string()], 5_000, Some(5_000), true),
        new_work_unit(id1, vec!["c111111".to_string()], 2_000, Some(2_000), true),
        new_work_unit(
            id_multi,
            vec!["m1".to_string(), "m2".to_string()],
            8_000,
            Some(9_000),
            true,
        ),
    ];

    let mut ledger = new_attribution_ledger();
    // Call at 1_500 is before both c111111 (2_000) and c222222 (5_000); must pick nearest (c111111).
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "call-1".to_string(),
            account: "work/feat".to_string(),
            model: "m1".to_string(),
            tokens: 100,
            cost_micros: 300,
            marks: WorkMarks::default(),
            timestamp: 1_500,
        },
        &units,
        14_400,
        14_400,
    );
    // Call at 3_200 is between c111111 (2_000) and c222222 (5_000); must pick c222222.
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "call-2".to_string(),
            account: "work/feat".to_string(),
            model: "m1".to_string(),
            tokens: 200,
            cost_micros: 600,
            marks: WorkMarks::default(),
            timestamp: 3_200,
        },
        &units,
        14_400,
        14_400,
    );
    // Later call at 4_500 also belongs to c222222.
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "call-3".to_string(),
            account: "work/feat".to_string(),
            model: "m1".to_string(),
            tokens: 150,
            cost_micros: 450,
            marks: WorkMarks::default(),
            timestamp: 4_500,
        },
        &units,
        14_400,
        14_400,
    );
    // Explicit tag after merge on c111111 must not break merged_at >= started_at.
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "call-after".to_string(),
            account: "work/feat".to_string(),
            model: "m1".to_string(),
            tokens: 50,
            cost_micros: 150,
            marks: keyed("c111111"),
            timestamp: 2_500,
        },
        &units,
        14_400,
        14_400,
    );

    assert_eq!(ledger.rows[0].work_unit_key.as_deref(), Some("c111111"));
    assert_eq!(ledger.rows[1].work_unit_key.as_deref(), Some("c222222"));
    assert_eq!(ledger.rows[2].work_unit_key.as_deref(), Some("c222222"));
    assert_eq!(ledger.rows[3].work_unit_key.as_deref(), Some("c111111"));
    assert!(check_conservation(&ledger, 500, 1_500));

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
    repo: &str,
    key: &str,
    commits: &[&str],
    started_at: u64,
    merged_at: Option<u64>,
) -> WorkUnit {
    new_work_unit(
        new_work_unit_id(repo.to_string(), key.to_string()).expect("valid id"),
        commits.iter().map(ToString::to_string).collect(),
        started_at,
        merged_at,
        true,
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
    names
        .iter()
        .map(|name| RepoName::parse(name).expect("valid name"))
        .collect()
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

/// Where one row goes, with a window and a lookback of 3600 seconds.
fn place(
    marks: WorkMarks,
    units: &[WorkUnit],
    timestamp: u64,
) -> (Option<String>, AttributionMethod) {
    let mut ledger = new_attribution_ledger();
    attribute_row_with_lookback(
        &mut ledger,
        UnattributedRow {
            call_id: "c".to_string(),
            account: "a".to_string(),
            model: "m".to_string(),
            tokens: 1,
            cost_micros: 1,
            marks,
            timestamp,
        },
        units,
        3_600,
        3_600,
    );
    let row = ledger.rows.remove(0);
    (row.work_unit_key, row.method)
}

fn tagged(key: &str) -> (Option<String>, AttributionMethod) {
    (Some(key.to_string()), AttributionMethod::ExplicitTag)
}

fn by_time(key: &str) -> (Option<String>, AttributionMethod) {
    (Some(key.to_string()), AttributionMethod::TimeWindowFallback)
}

const NOWHERE: (Option<String>, AttributionMethod) = (None, AttributionMethod::Unallocated);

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
    assert_eq!(place(commit_marks(&["aaaa111"]), &twins, 1), NOWHERE);

    // A hash is not narrowed by the repositories of the row.
    let elsewhere = WorkMarks {
        repos: repos(&["other/x"]),
        ..commit_marks(&["cccc333"])
    };
    assert_eq!(place(elsewhere, &units, 1), tagged("cccc333"));

    let empty = [unit_of("acme/demo", "none", &[""], 10_000, Some(20_000))];
    assert_eq!(place(commit_marks(&["aaaa111"]), &empty, 1), NOWHERE);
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
        by_time("other/x#12")
    );

    assert_eq!(
        place(number_marks(&[], "12"), &units, 29_000),
        by_time("cccc333")
    );
    assert_eq!(
        place(number_marks(&["acme/demo"], "5"), &units, 29_000),
        by_time("cccc333")
    );
    let not_collected = WorkMarks {
        repos: repos(&["third/z"]),
        ..WorkMarks::default()
    };
    assert_eq!(place(not_collected, &units, 29_000), NOWHERE);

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
        tagged("demo#12")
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
