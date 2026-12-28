//! Management accounting from calls and events to figures, on one small example.

use std::collections::BTreeMap;

use runcollect_core::entry::{
    Account, CallId, Entry, Links, Mark, MoveBook, Outside, Span, Voucher, place,
};
use runcollect_core::item::{
    Condition, Definition, ItemBook, ItemId, ItemRefused, ItemVersion, LossBasis, Measure,
    MeasureItem, ObjectItem, OutcomeItem, Quantity, State, Sum, Tie,
};
use runcollect_core::object::{At, Event, EventKind, History, ObjectId, Unit};
use runcollect_core::outcome::{judge, read};
use runcollect_core::statement::{Statement, measure, state};

const DAY: u64 = 86_400;
const USD: u64 = 1_000_000;

fn pull_request(key: &str) -> ObjectId {
    ObjectId {
        repo: "demo".to_owned(),
        unit: Unit::PullRequest,
        key: key.to_owned(),
    }
}

fn event(day: u64, kind: EventKind) -> Event {
    Event {
        at: At(day * DAY),
        kind,
        lines: 0,
        by: None,
    }
}

fn number(key: &str) -> Mark {
    Mark {
        tie: Tie::PullRequest,
        repo: "demo".to_owned(),
        key: key.to_owned(),
    }
}

fn pull_requests() -> ObjectItem {
    ObjectItem {
        unit: Unit::PullRequest,
        ties: vec![Tie::Commit, Tie::PullRequest],
    }
}

/// An outcome recognized by `kind`, and final a week later.
fn outcome_by(kind: EventKind) -> OutcomeItem {
    OutcomeItem {
        of: ItemId("pr".to_owned()),
        recognize: Condition::Happened(kind),
        settle: Condition::DaysSince(kind, 7),
        reverse: Condition::Happened(EventKind::Reverted),
        abandon: Condition::Happened(EventKind::Closed),
        loss: LossBasis::LinesRemoved,
    }
}

/// $10 on pull request 1 (3 for research, 7 for building), $4 on 2, and $2 of a
/// call that says nothing.
fn entries() -> Vec<Entry> {
    let links = Links {
        objects: ["1", "2"]
            .map(|key| {
                (
                    number(key),
                    BTreeMap::from([(pull_request(key), Span::default())]),
                )
            })
            .into(),
        heard: BTreeMap::from([("demo".to_owned(), At(10 * DAY))]),
    };
    [
        ("a", "research", 3, vec![number("1")]),
        ("b", "building", 7, vec![number("1")]),
        ("c", "building", 4, vec![number("2")]),
        ("d", "building", 2, vec![]),
    ]
    .into_iter()
    .map(|(call, account, usd, marks)| {
        let voucher = Voucher {
            call: CallId(call.to_owned()),
            at: At(0),
            account: Some(Account(account.to_owned())),
            cost_micros: Some(usd * USD),
            marks,
        };
        place(voucher, &pull_requests(), &links, &MoveBook::default())
    })
    .collect()
}

/// Pull request 1 was merged on day 1, and lost 20 of its 100 lines on day 3.
/// Pull request 2 is open.
fn histories() -> BTreeMap<ObjectId, History> {
    let removed = Event {
        lines: 20,
        ..event(3, EventKind::LinesRemoved)
    };
    let one = vec![
        event(0, EventKind::Opened),
        event(0, EventKind::ChecksFailed),
        event(1, EventKind::ChecksPassed),
        event(1, EventKind::Merged),
        removed,
    ];
    let two = vec![event(2, EventKind::Opened)];
    BTreeMap::from([
        (pull_request("1"), History::new(one, 100, At(10 * DAY))),
        (pull_request("2"), History::new(two, 50, At(10 * DAY))),
    ])
}

fn statement_by(kind: EventKind) -> Statement {
    let outcomes = histories()
        .iter()
        .map(|(id, history)| (id.clone(), read(history, &outcome_by(kind), At(u64::MAX))))
        .collect();
    state(&entries(), &outcomes).expect("every object has a history")
}

fn over(sum: Sum, states: &[State]) -> Quantity {
    Quantity {
        sum,
        states: states.to_vec(),
    }
}

#[test]
fn the_costs_stand_beside_what_came_of_them() {
    let made = statement_by(EventKind::Merged);

    let lines: Vec<_> = made
        .lines
        .iter()
        .map(|line| {
            let account = line.account.as_ref().map(|account| account.0.as_str());
            (
                line.object.key.as_str(),
                account,
                line.state,
                line.amount.micros,
                line.loss_micros,
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            ("1", Some("building"), State::Settled, 7_000_000, 1_400_000),
            ("1", Some("research"), State::Settled, 3_000_000, 600_000),
            ("2", Some("building"), State::Open, 4_000_000, 0),
        ]
    );
    assert_eq!(made.outside[&Outside::NoMark].micros, 2_000_000);
    assert_eq!(made.total.micros, 16_000_000);
}

#[test]
fn the_measures_are_divisions_of_the_statement() {
    let made = statement_by(EventKind::Merged);
    let done = [State::Recognized, State::Settled];

    let cost = measure(&made, &over(Sum::Cost, &done), &over(Sum::Count, &done));
    assert_eq!((cost.over, cost.under), (10_000_000, 1));

    let settled = [State::Settled];
    let kept = measure(
        &made,
        &over(Sum::Kept, &settled),
        &over(Sum::Cost, &settled),
    );
    assert_eq!((kept.over, kept.under), (8_000_000, 10_000_000));
}

#[test]
fn another_outcome_item_changes_the_states_and_no_cost() {
    let merged = statement_by(EventKind::Merged);
    let released = statement_by(EventKind::Released);

    assert!(released.lines.iter().all(|line| line.state == State::Open));
    assert_eq!(released.total, merged.total);
    assert_eq!(released.outside, merged.outside);
}

#[test]
fn a_reversal_counts_whole_before_the_end_and_apart_after_it() {
    let item = outcome_by(EventKind::Merged);
    let reverted_on = |day| {
        let events = vec![event(1, EventKind::Merged), event(day, EventKind::Reverted)];
        read(
            &History::new(events, 100, At(20 * DAY)),
            &item,
            At(u64::MAX),
        )
    };

    let early = reverted_on(3);
    assert_eq!(early.state, State::Reversed);
    assert!(early.late.is_empty());

    let late = reverted_on(12);
    assert_eq!(late.state, State::Settled);
    assert_eq!(late.settled_at, Some(At(8 * DAY)));
    assert_eq!(late.late.len(), 1);
    assert_eq!(late.late[0].at, At(12 * DAY));
}

#[test]
fn what_was_not_heard_is_not_read_as_nothing() {
    let events = vec![event(1, EventKind::Merged)];
    let item = outcome_by(EventKind::Merged);
    // A month has gone by, but it was last asked on day 5.
    let outcome = read(&History::new(events, 1, At(5 * DAY)), &item, At(30 * DAY));

    assert_eq!(outcome.state, State::Recognized);
    assert_eq!(outcome.as_of, At(5 * DAY));
}

#[test]
fn the_first_checks_decide_and_no_checks_are_no_verdict() {
    let checked = Condition::Any(vec![
        Condition::Happened(EventKind::ChecksPassed),
        Condition::Happened(EventKind::ChecksFailed),
    ]);
    let first_passed = Condition::FirstIs(EventKind::ChecksPassed, vec![EventKind::ChecksFailed]);
    let verdict = |key| {
        judge(
            &histories()[&pull_request(key)],
            &checked,
            &first_passed,
            At(u64::MAX),
        )
    };

    assert_eq!(verdict("1"), Some(false));
    assert_eq!(verdict("2"), None);
}

#[test]
fn items_are_registered_changed_and_retired_with_their_versions_kept() {
    let id = |id: &str| ItemId(id.to_owned());
    let version = |name: &str, definition| ItemVersion {
        name: name.to_owned(),
        definition,
        at: At(0),
    };
    let done = [State::Settled];
    let cost_of = |of: &str| {
        Definition::Measure(MeasureItem {
            of: id(of),
            measure: Measure::Ratio {
                over: over(Sum::Cost, &done),
                under: over(Sum::Count, &done),
            },
        })
    };
    let delivery = Definition::Outcome(outcome_by(EventKind::Merged));
    let mut book = ItemBook::default();

    // An outcome is of an object item, which has to be there first.
    let refused = book.register(id("delivery"), version("Delivery", delivery.clone()));
    assert_eq!(refused, Err(ItemRefused::NotOf(id("pr"))));

    let object = Definition::Object(pull_requests());
    assert_eq!(
        book.register(id("pr"), version("Pull request", object)),
        Ok(1)
    );
    assert_eq!(
        book.register(id("delivery"), version("Delivery", delivery)),
        Ok(1)
    );
    assert_eq!(
        book.register(id("cost"), version("Cost", cost_of("delivery"))),
        Ok(1)
    );
    let wrong = book.register(id("other"), version("Other", cost_of("pr")));
    assert_eq!(wrong, Err(ItemRefused::NotOf(id("pr"))));

    let released = Definition::Outcome(outcome_by(EventKind::Released));
    assert_eq!(
        book.register(id("delivery"), version("Release", released)),
        Ok(2)
    );
    assert_eq!(book.versions(&id("delivery"))[0].name, "Delivery");

    assert_eq!(book.retire(&id("delivery")), Ok(()));
    assert_eq!(book.current(&id("delivery")), None);
    assert_eq!(book.versions(&id("delivery")).len(), 2);
}
