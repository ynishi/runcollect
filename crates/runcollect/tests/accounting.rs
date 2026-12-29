//! From ledgers and kept facts to the accounts.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use runcollect::accounts::{Accounts, Measured, Reading, draw_up};
use runcollect::app::{FactStore, book_of};
use runcollect::entry::{CallId, Mark, MoveBook, Place};
use runcollect::fact::{
    Authored, Fact, FactBook, Intake, PullEnd, Run, RunEnd, Stream, checks_to_take,
};
use runcollect::infra::{
    JsonlFactStore, format_accounts_json, format_samples_jsonl, parse_items, read_ledgers,
};
use runcollect::item::{ItemId, LineId, State, Tie};
use runcollect::object::At;
use runcollect::period::{Step, UtcOffset};
use runcollect::valuation::Charge;

const DAY: u64 = 86_400;
const REPO: &str = "acme/demo";

const ITEMS: &str = r#"[
  {"id": "pr", "name": "Pull request", "at": "2026-01-01T00:00:00Z",
   "object": {"unit": "pull_request", "ties": ["commit", "pull_request", "issue", "worktree", "branch"]}},
  {"id": "delivery", "name": "Delivery", "at": "2026-01-01T00:00:00Z",
   "outcome": {"of": "pr", "recognize": {"happened": "merged"},
               "settle": {"days_since": ["merged", 7]}, "reverse": {"happened": "reverted"},
               "abandon": {"happened": "closed"}, "loss": "lines_removed"}},
  {"id": "first", "name": "First checks", "at": "2026-01-01T00:00:00Z",
   "measure": {"of": "delivery", "verdict": {
     "judged": {"any": [{"happened": "checks_passed"}, {"happened": "checks_failed"}]},
     "good": {"first_is": ["checks_passed", ["checks_failed"]]}}}},
  {"id": "as-reported", "name": "As reported", "at": "2026-01-01T00:00:00Z",
   "valuation": {"priced": "reported"}},
  {"id": "performance", "name": "At list prices", "at": "2026-01-01T00:00:00Z",
   "valuation": {"priced": "list"}},
  {"id": "paid", "name": "The fee, given to the calls", "at": "2026-01-01T00:00:00Z",
   "valuation": {"apportioned": "list"}},
  {"id": "paid-apart", "name": "The fee in one sum", "at": "2026-01-01T00:00:00Z",
   "valuation": "apart"}
]"#;

/// Three calls: one names a branch commit by its short hash, one an issue, and
/// one nothing. The tool call says it made that commit.
const LEDGER: &str = r##"{"tokenprobe_rows":{"version":1}}
{"row":"call","call":"a","session":"s","at":"1970-01-01T01:00:00Z","model":"m","costs":{"reported":{"usd":"3"},"list":{"usd":"1"}},"tokens":{"input":1000000},"account":{"path":["work","research"]},"tags":[{"tag":"#commit:abcdef1","from":[]}]}
{"row":"call","call":"b","session":"s","at":"1970-01-01T02:00:00Z","model":"m","costs":{"reported":{"usd":"7"},"list":{"usd":"3"}},"tokens":{"input":3000000},"account":{"unlabelled":"not_covered"},"tags":[{"tag":"#repo:Acme/demo","from":[]},{"tag":"#issue:4","from":[]}]}
{"row":"call","call":"c","session":"s","at":"1970-01-01T03:00:00Z","model":"m","costs":{"reported":{"usd":"2"},"list":{"absent":"tokens_differ"}},"account":{"unlabelled":"not_covered"},"tags":[]}
{"row":"tool_call","tool_call":"t","asked_by":"a","session":"s","made":[{"commit":"abcdef1","how":"new"}],"tags":[]}
{"end":{"calls":3}}
"##;

fn directory(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("a directory for the test");
    path
}

fn checked(run: u64, commit: &str, hour: u64, passed: bool) -> Fact {
    Fact::Checked {
        repo: REPO.to_owned(),
        run,
        attempt: 1,
        branch: "feat/x".to_owned(),
        commit: commit.to_owned(),
        at: At(hour * 3600),
        passed,
    }
}

/// Pull request 5 closes issue 4 and was squashed on day 1. Its first commit is
/// not in it any more, after a forced push.
fn intakes(ledger: Vec<Fact>) -> Vec<Intake> {
    let repo = || REPO.to_owned();
    let pull = Fact::Pull {
        repo: repo(),
        number: 5,
        opened_at: At(3600),
        updated_at: At(DAY),
        branch: "feat/x".to_owned(),
        commits: vec!["abcdef1234".to_owned()],
        authored: BTreeMap::new(),
        closes: vec![4],
        end: PullEnd::Merged {
            at: At(DAY),
            commit: "5555555555".to_owned(),
        },
    };
    let merged = Fact::Commit {
        repo: repo(),
        hash: "5555555555".to_owned(),
        at: At(DAY),
        lines_written: 10,
        authored: None,
    };
    let checks = vec![
        checked(1, "0000000", 5, false),
        checked(2, "0000000", 4, true),
        checked(3, "abcdef1234", 6, true),
    ];
    [
        (Stream::Commits(repo()), vec![merged]),
        (Stream::Pulls(repo()), vec![pull]),
        (Stream::Checks(repo()), checks),
        (Stream::Ledger, ledger),
    ]
    .into_iter()
    .map(|(stream, facts)| Intake {
        stream,
        heard_at: At(9 * DAY),
        facts,
    })
    .collect()
}

/// The accounts of the ledger, valued by the item `valued`, with a fee of $100
/// for the month.
fn accounts(name: &str, valued: &str) -> Accounts {
    let ledger = directory(name).join("rows.jsonl");
    fs::write(&ledger, LEDGER).expect("a ledger");
    let book = book_of(intakes(read_ledgers(&[ledger]).expect("a readable ledger")));
    let fee = Charge {
        from: At(0),
        until: At(30 * DAY),
        models: Vec::new(),
        micros: 100_000_000,
    };
    let items = parse_items(ITEMS).expect("items that are registered");
    let reading = Reading {
        by: &ItemId("delivery".to_owned()),
        valued: &ItemId(valued.to_owned()),
        charges: &[fee],
        now: At(30 * DAY),
    };
    draw_up(&book, &items, &MoveBook::default(), &reading).expect("accounts")
}

#[test]
fn one_piece_of_work_has_its_cost_by_what_is_asked() {
    let of = |valued: &str| {
        let made = accounts(&format!("valued-{valued}"), valued);
        let on_the_pull: u128 = made
            .statement
            .lines
            .iter()
            .map(|line| line.amount.micros)
            .sum();
        let total = made.statement.total;
        (on_the_pull, total.micros, total.unpriced, made.apart)
    };

    assert_eq!(of("as-reported"), (10_000_000, 12_000_000, 0, 0));
    // The call without tokens has no list price, and what was reported of it does
    // not stand in for that.
    assert_eq!(of("performance"), (4_000_000, 4_000_000, 1, 0));
    assert_eq!(of("paid"), (100_000_000, 100_000_000, 1, 0));
    assert_eq!(of("paid-apart"), (0, 0, 0, 100_000_000));
}

/// Two pull requests in turn have one branch name, and a session goes on naming
/// the branch it was on before.
#[test]
fn a_call_is_for_the_pull_request_its_worktree_was_of_at_that_time() {
    let pull = |number: u64, branch: &str, opened: u64, merged: Option<u64>| Fact::Pull {
        repo: REPO.to_owned(),
        number,
        opened_at: At(opened * 3600),
        updated_at: At(0),
        branch: branch.to_owned(),
        commits: Vec::new(),
        authored: BTreeMap::new(),
        closes: Vec::new(),
        end: merged.map_or(PullEnd::Open, |hour| PullEnd::Merged {
            at: At(hour * 3600),
            commit: format!("{number}{number}{number}{number}"),
        }),
    };
    let pulls = vec![
        pull(1, "feat/login", 3, Some(4)),
        pull(2, "fix/login", 7, Some(8)),
        pull(3, "feat/other", 1, None),
    ];
    let call = |id: &str, hour: u64, site: &str| {
        format!(
            r##"{{"row":"call","call":"{id}","session":"s","at":"1970-01-01T{hour:02}:00:00Z","costs":{{"reported":{{"usd":"1"}}}},{site},"tags":[{{"tag":"#repo:{REPO}","from":[]}}]}}"##
        )
    };
    let untagged =
        |row: String| row.replace(&format!(r##"{{"tag":"#repo:{REPO}","from":[]}}"##), "");
    let in_repo = |repo: &str| {
        format!(
            r#""worktree":null,"branch":"main","work":{{"worktree":"login","repo":"{repo}","rests_on":"worked_on"}}"#
        )
    };
    let rows = [
        call("first", 2, r#""worktree":"login","branch":"feat/other""#),
        call("between", 6, r#""worktree":"login","branch":"feat/login""#),
        call("after", 9, r#""worktree":"login","branch":null"#),
        call("branch", 9, r#""worktree":null,"branch":"feat/other""#),
        call("main", 9, r#""worktree":null,"branch":"main""#),
        call(
            "for",
            7,
            r#""worktree":null,"branch":"main","work":{"worktree":"login","rests_on":"worked_on"}"#,
        ),
        call(
            "there",
            2,
            r#""worktree":"short","branch":"feat/other","work":{"worktree":"short","rests_on":"worked_on"}"#,
        ),
        call(
            "several",
            7,
            r#""worktree":null,"branch":"main","work":{"several":[{"worktree":"login"},{"worktree":"other"}],"rests_on":"prompt"}"#,
        ),
        // No person says the repository; the ledger does, of the place it names.
        untagged(call("ledger", 7, &in_repo(REPO))),
        untagged(call("elsewhere", 7, &in_repo("acme/other"))),
    ];
    let ledger = directory("sites").join("rows.jsonl");
    fs::write(&ledger, rows.join("\n")).expect("a ledger");
    let heard = |stream, facts| Intake {
        stream,
        heard_at: At(DAY),
        facts,
    };
    let book = book_of(vec![
        heard(Stream::Commits(REPO.to_owned()), Vec::new()),
        heard(Stream::Pulls(REPO.to_owned()), pulls),
        heard(Stream::Checks(REPO.to_owned()), Vec::new()),
        heard(
            Stream::Ledger,
            read_ledgers(&[ledger]).expect("a readable ledger"),
        ),
    ]);
    let reading = Reading {
        by: &ItemId("delivery".to_owned()),
        valued: &ItemId("as-reported".to_owned()),
        charges: &[],
        now: At(DAY),
    };
    let items = parse_items(ITEMS).expect("items that are registered");
    let made = draw_up(&book, &items, &MoveBook::default(), &reading).expect("accounts");
    let place = |id: &str| {
        let entry = made
            .entries
            .iter()
            .find(|entry| entry.call.0 == id)
            .expect(id);
        match &entry.place {
            Place::On(object) => object.key.clone(),
            Place::Shared(objects) => {
                let keys: Vec<&str> = objects.iter().map(|object| object.key.as_str()).collect();
                format!("shared by {}", keys.join(" and "))
            }
            other => format!("{other:?}"),
        }
    };
    assert_eq!(
        ["first", "between", "after", "branch", "main"].map(place),
        ["1", "2", "Outside(NoObject)", "3", "Outside(NoObject)"]
    );
    // Made in the main checkout, for the work the ledger names.
    assert_eq!(["for", "several"].map(place), ["2", "shared by 2 and 3"]);
    // By the repository the ledger names, and a worktree of the same name in another.
    assert_eq!(
        ["ledger", "elsewhere"].map(place),
        ["2", "Outside(NotHeard)"]
    );
    // Worked on where it was made, in a worktree with a branch of another name.
    assert_eq!(place("there"), "3");
}

#[test]
fn kept_facts_give_the_accounts_of_the_calls() {
    let dir = directory("accounts");
    let ledger = dir.join("rows.jsonl");
    fs::write(&ledger, LEDGER).expect("a ledger");
    let mut store = JsonlFactStore::new(dir.join("facts.jsonl"));
    for intake in intakes(read_ledgers(&[ledger]).expect("a readable ledger")) {
        store.append(&intake).expect("kept");
    }

    let book = book_of(store.read().expect("read again"));
    let items = parse_items(ITEMS).expect("items that are registered");
    let reading = Reading {
        by: &ItemId("delivery".to_owned()),
        valued: &ItemId("as-reported".to_owned()),
        charges: &[],
        now: At(30 * DAY),
    };
    let accounts = draw_up(&book, &items, &MoveBook::default(), &reading).expect("accounts");

    let lines: Vec<_> = accounts
        .statement
        .lines
        .iter()
        .map(|line| {
            let account = line.account.as_ref().map(|account| account.0.as_str());
            (account, line.state, line.amount.micros)
        })
        .collect();
    assert_eq!(
        lines,
        [
            (None, State::Settled, 7_000_000),
            (Some("work/research"), State::Settled, 3_000_000),
        ]
    );
    assert_eq!(accounts.statement.total.micros, 12_000_000);
    // One of the two workflows failed on the commit that was pushed over.
    let [(_, Measured::Verdicts(first))] = accounts.measures.as_slice() else {
        panic!("one measure: {:?}", accounts.measures);
    };
    assert_eq!(first.values().collect::<Vec<_>>(), [&false]);
    let at = "1970-01-02T00:00:00Z";
    assert_eq!(
        format_samples_jsonl(&accounts).expect("records"),
        format!(
            r##"{{"kind":"trial","v":1,"id":"acme/demo#5","unit":"acme/demo#5","cell":"delivery","at":"{at}","conditions":{{"repo":"acme/demo","state":"settled"}},"cost":10.0,"values":{{"lost":0.0,"lost_late":0.0}}}}
{{"kind":"judgement","v":1,"lens":"first","unit":"acme/demo#5","verdict":"bad","at":"{at}"}}
"##
        )
    );
    let json: serde_json::Value = serde_json::from_str(
        &format_accounts_json(&accounts, UtcOffset::parse("+09:00").expect("an offset"))
            .expect("JSON"),
    )
    .expect("JSON");
    let object = &json["objects"][0];
    assert_eq!(object["object"], "acme/demo#5");
    assert_eq!(object["amount"]["micros"], 10_000_000);
    let summary = &json["summary"];
    assert_eq!(summary["states"][0]["state"], "settled");
    for all in [
        &summary["on_objects"],
        &summary["states"][0],
        &summary["repos"][0],
    ] {
        assert_eq!(all["amount"], object["amount"]);
        assert_eq!(all["kept_micros"], 10_000_000);
    }
    let uses = summary["accounts"].as_array().expect("a list");
    let uses: Vec<_> = uses
        .iter()
        .map(|one| (one["account"].as_str(), one["share"].as_f64()))
        .collect();
    assert_eq!(
        uses,
        [(None, Some(0.7)), (Some("work/research"), Some(0.3))]
    );
    assert_eq!(summary["allocated"]["of_micros"], 12_000_000);
    assert_eq!(summary["outside"]["micros"], 2_000_000);

    // It was all used in the week it was merged in, and was final in a later one.
    let periods = &json["periods"];
    assert_eq!(periods["utc_offset"], "+09:00");
    for step in ["days", "weeks", "months"] {
        let rows = periods[step].as_array().expect("a list");
        let sum = |of: &dyn Fn(&serde_json::Value) -> &serde_json::Value| {
            let numbers = rows.iter().map(|row| of(row).as_u64().expect("a number"));
            numbers.sum::<u64>()
        };
        assert_eq!(sum(&|row| &row["used"]["micros"]), 12_000_000, "{step}");
        assert_eq!(sum(&|row| &row["on_objects"]["micros"]), 10_000_000);
        assert_eq!(sum(&|row| &row["recognized"]["objects"]), 1);
        assert_eq!(sum(&|row| &row["settled"]["objects"]), 1);
        assert_eq!(sum(&|row| &row["settled"]["kept_micros"]), 10_000_000);
    }
    let from = |step: &str| -> Vec<&str> {
        let rows = periods[step].as_array().expect("a list");
        let rows = rows.iter().map(|row| row["from"].as_str().expect("a day"));
        rows.collect()
    };
    assert_eq!(from("weeks"), ["1969-12-29", "1970-01-05"]);
    assert_eq!(from("months"), ["1970-01-01"]);
}

#[test]
fn a_day_begins_where_the_clock_says() {
    let first = |offset: &str, at: u64, step: Step| {
        let offset = UtcOffset::parse(offset).expect(offset);
        step.first(offset.day_of(At(at))).date()
    };
    // 2024-02-29T20:00:00Z, a Thursday.
    let at = 1_709_236_800;
    assert_eq!(first("+00:00", at, Step::Day), (2024, 2, 29));
    assert_eq!(first("+09:00", at, Step::Day), (2024, 3, 1));
    assert_eq!(first("-03:30", at, Step::Day), (2024, 2, 29));
    assert_eq!(first("+09:00", at, Step::Week), (2024, 2, 26));
    assert_eq!(first("+00:00", at, Step::Month), (2024, 2, 1));
    assert_eq!(first("+09:00", at, Step::Month), (2024, 3, 1));
    for wrong in ["", "09:00", "+9:00", "+09:60", "+14:01", "+0900", "+-1:00"] {
        assert_eq!(UtcOffset::parse(wrong), None, "{wrong}");
    }
}

#[test]
fn taking_the_same_in_again_adds_nothing() {
    let mut book = book_of(intakes(Vec::new()));
    let before = book.clone();
    for intake in intakes(Vec::new()) {
        let taken = book.take(intake);
        assert_eq!(
            (taken.new, taken.versions, taken.conflicts.len()),
            (0, 0, 0)
        );
        assert!(taken.added.facts.is_empty());
    }
    assert!(book.facts().eq(before.facts()));
}

#[test]
fn an_intake_that_broke_off_is_not_read_and_not_built_on() {
    let path = directory("broken").join("facts.jsonl");
    let mut store = JsonlFactStore::new(&path);
    let all = intakes(Vec::new());
    store.append(&all[0]).expect("kept");
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("the file");
    file.write_all(b"{\"v\":1,\"stream\":\"ledger\",\"heard")
        .expect("half a line");

    assert_eq!(store.read().expect("read"), all[..1]);
    store.append(&all[1]).expect("kept");
    assert_eq!(store.read().expect("read"), all[..2]);
}

#[test]
fn an_item_that_says_nothing_is_refused() {
    let items = ITEMS.replace(
        r#"["commit", "pull_request", "issue", "worktree", "branch"]"#,
        "[]",
    );
    assert!(parse_items(&items).is_err());
}

// ============================================================================
// From facts to the accounts, rule by rule
// ============================================================================

/// A commit of the default branch, made on `day`.
fn commit(hash: &str, day: u64, lines_written: u64) -> Fact {
    Fact::Commit {
        repo: REPO.to_owned(),
        hash: hash.to_owned(),
        at: At(day * DAY),
        lines_written,
        authored: None,
    }
}

/// A pull request that was merged on `day` as the commit `merged_as`.
fn merged(number: u64, day: u64, merged_as: &str, commits: &[&str]) -> Fact {
    Fact::Pull {
        repo: REPO.to_owned(),
        number,
        opened_at: At(0),
        updated_at: At(day * DAY),
        branch: format!("feat/{number}"),
        commits: commits.iter().map(ToString::to_string).collect(),
        authored: BTreeMap::new(),
        closes: Vec::new(),
        end: PullEnd::Merged {
            at: At(day * DAY),
            commit: merged_as.to_owned(),
        },
    }
}

fn removed(by: &str, of: &str, lines: u64) -> Fact {
    Fact::LinesRemoved {
        repo: REPO.to_owned(),
        by: by.to_owned(),
        of: of.to_owned(),
        lines,
    }
}

fn reverted(by: &str, of: &str) -> Fact {
    Fact::Reverted {
        repo: REPO.to_owned(),
        by: by.to_owned(),
        of: of.to_owned(),
    }
}

/// A call of $10 with one mark.
fn call(id: &str, tie: Tie, repo: &str, key: &str) -> Fact {
    Fact::Call {
        call: CallId(id.to_owned()),
        at: At(DAY),
        session: "s".to_owned(),
        model: "m".to_owned(),
        tokens: None,
        lines: BTreeMap::from([(LineId("reported".to_owned()), 10_000_000)]),
        account: None,
        marks: vec![Mark {
            tie,
            repo: repo.to_owned(),
            key: key.to_owned(),
        }],
    }
}

/// A call of $10 for a pull request.
fn call_for(number: u64) -> Fact {
    let key = number.to_string();
    call(&format!("for-{key}"), Tie::PullRequest, REPO, &key)
}

/// All of the repository, heard on day 60.
fn heard(facts: Vec<Fact>) -> FactBook {
    let intake = |stream, facts| Intake {
        stream,
        heard_at: At(60 * DAY),
        facts,
    };
    book_of(vec![
        intake(Stream::Commits(REPO.to_owned()), facts),
        intake(Stream::Pulls(REPO.to_owned()), Vec::new()),
        intake(Stream::Checks(REPO.to_owned()), Vec::new()),
    ])
}

fn drawn_up(book: &FactBook) -> Accounts {
    let reading = Reading {
        by: &ItemId("delivery".to_owned()),
        valued: &ItemId("as-reported".to_owned()),
        charges: &[],
        now: At(60 * DAY),
    };
    let items = parse_items(ITEMS).expect("items that are registered");
    draw_up(book, &items, &MoveBook::default(), &reading).expect("accounts")
}

/// What came of each pull request with a call, and what of its cost was lost.
fn losses(made: &Accounts) -> Vec<(&str, State, u128)> {
    let lines = made.statement.lines.iter();
    lines
        .map(|line| (line.object.key.as_str(), line.state, line.loss_micros))
        .collect()
}

/// The day, the pull request and the amount of each loss after the end.
fn late(made: &Accounts) -> Vec<(u64, &str, u128)> {
    let lines = made.statement.late.iter();
    lines
        .map(|line| (line.at.0 / DAY, line.object.key.as_str(), line.loss_micros))
        .collect()
}

fn place_of<'a>(made: &'a Accounts, call: &str) -> &'a Place {
    let entry = made.entries.iter().find(|entry| entry.call.0 == call);
    &entry.expect("the call").place
}

fn verdicts(made: &Accounts) -> Vec<(&str, bool)> {
    let [(_, Measured::Verdicts(first))] = made.measures.as_slice() else {
        panic!("one measure: {:?}", made.measures);
    };
    let verdicts = first.iter();
    verdicts
        .map(|(object, good)| (object.key.as_str(), *good))
        .collect()
}

/// A commit of day 2 came to the default branch on day 20, long after the pull
/// request whose lines it removes was final.
#[test]
fn what_an_old_commit_removes_is_lost_when_it_is_merged() {
    let made = drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("b1", 2, 0),
        commit("b2", 20, 0),
        merged(1, 1, "a1", &[]),
        merged(2, 20, "b2", &["b1"]),
        removed("b1", "a1", 50),
        call_for(1),
    ]));
    assert_eq!(losses(&made), [("1", State::Settled, 0)]);
    assert_eq!(late(&made), [(20, "1", 5_000_000)]);
}

#[test]
fn a_pull_request_that_takes_its_own_commit_back_is_not_reversed() {
    let made = drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("a2", 1, 0),
        commit("a3", 2, 0),
        merged(1, 2, "a3", &["a1", "a2"]),
        reverted("a2", "a1"),
        call_for(1),
    ]));
    assert_eq!(losses(&made), [("1", State::Settled, 0)]);
}

/// Pull request 2 takes back 1, and 3 takes back 2.
fn taken_back_and_put_in_again(back: u64, again: u64) -> Accounts {
    drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("b1", back, 0),
        commit("c1", again, 100),
        merged(1, 1, "a1", &[]),
        merged(2, back, "b1", &[]),
        merged(3, again, "c1", &[]),
        reverted("b1", "a1"),
        removed("b1", "a1", 100),
        reverted("c1", "b1"),
        call_for(1),
    ]))
}

#[test]
fn what_is_put_in_again_is_lost_only_if_it_was_final() {
    let before = taken_back_and_put_in_again(3, 5);
    assert_eq!(losses(&before), [("1", State::Settled, 0)]);
    assert!(late(&before).is_empty());

    let after = taken_back_and_put_in_again(10, 12);
    assert_eq!(losses(&after), [("1", State::Settled, 0)]);
    assert_eq!(late(&after), [(10, "1", 10_000_000)]);
}

/// One pull request brings in both the commit that takes 1 back and the one that
/// puts it in again. The hashes are in the other order.
#[test]
fn what_is_taken_back_and_put_in_again_at_one_moment_stands() {
    let made = drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("b9", 2, 0),
        commit("b1", 3, 0),
        commit("b5", 4, 0),
        merged(1, 1, "a1", &[]),
        merged(2, 4, "b5", &["b9", "b1"]),
        reverted("b9", "a1"),
        reverted("b1", "b9"),
        call_for(1),
    ]));
    assert_eq!(losses(&made), [("1", State::Settled, 0)]);
}

#[test]
fn all_that_one_commit_took_back_is_put_in_again() {
    let made = drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("b1", 1, 100),
        commit("c1", 2, 0),
        commit("d1", 3, 0),
        merged(1, 1, "a1", &[]),
        merged(2, 1, "b1", &[]),
        merged(3, 2, "c1", &[]),
        merged(4, 3, "d1", &[]),
        reverted("c1", "a1"),
        reverted("c1", "b1"),
        reverted("d1", "c1"),
        call_for(1),
        call_for(2),
    ]));
    let settled = State::Settled;
    assert_eq!(losses(&made), [("1", settled, 0), ("2", settled, 0)]);
}

/// The branch `feat/x` was used by pull request 1 until day 1, and then by 2.
#[test]
fn checks_are_of_the_pull_request_that_had_the_branch_then() {
    let on_the_branch = |number: u64, opened: u64, day: u64| {
        let Fact::Pull {
            repo,
            number,
            updated_at,
            commits,
            authored,
            closes,
            end,
            ..
        } = merged(number, day, "0", &[])
        else {
            unreachable!("a pull request");
        };
        Fact::Pull {
            repo,
            number,
            opened_at: At(opened * DAY),
            updated_at,
            branch: "feat/x".to_owned(),
            commits,
            authored,
            closes,
            end,
        }
    };
    let made = drawn_up(&heard(vec![
        on_the_branch(1, 0, 1),
        on_the_branch(2, 2, 4),
        checked(1, "a1", 12, false),
        checked(2, "b1", 3 * 24, true),
    ]));
    assert_eq!(verdicts(&made), [("1", false), ("2", true)]);
}

/// Pull request 2 was cut from the branch of 1, and has its commit too.
#[test]
fn a_commit_of_two_pull_requests_is_the_work_of_the_first_one_merged() {
    let made = drawn_up(&heard(vec![
        commit("a1", 1, 100),
        commit("a2", 1, 0),
        commit("b1", 3, 0),
        commit("c1", 4, 0),
        merged(1, 1, "a2", &["a1"]),
        merged(2, 3, "b1", &["a1"]),
        merged(3, 4, "c1", &[]),
        removed("c1", "a1", 50),
        call_for(1),
        call_for(2),
        call("of-both", Tie::Commit, "", "a1"),
    ]));
    let settled = State::Settled;
    assert_eq!(
        losses(&made),
        [("1", settled, 5_000_000), ("2", settled, 0)]
    );
    let Place::Shared(objects) = place_of(&made, "of-both") else {
        panic!("not shared: {:?}", place_of(&made, "of-both"));
    };
    let keys: Vec<_> = objects.iter().map(|object| object.key.as_str()).collect();
    assert_eq!(keys, ["1", "2"]);
}

/// Pull request 1 has the commits a1 and a2, which a rebase made d1 and d2 of.
/// Pull request 2 removes lines of d1.
fn rebased(is_known: bool) -> Accounts {
    let author = |day: u64, subject: &str| Authored {
        at: At(day),
        subject: subject.to_owned(),
    };
    let on_default = |hash: &str, lines_written, made: Authored| Fact::Commit {
        repo: REPO.to_owned(),
        hash: hash.to_owned(),
        at: At(DAY),
        lines_written,
        authored: is_known.then_some(made),
    };
    let mut pull = merged(1, 1, "d2", &["a1", "a2"]);
    if let Fact::Pull { authored, .. } = &mut pull
        && is_known
    {
        authored.insert("a1".to_owned(), author(1, "one"));
        authored.insert("a2".to_owned(), author(2, "two"));
    }
    drawn_up(&heard(vec![
        on_default("d1", 100, author(1, "one")),
        on_default("d2", 0, author(2, "two")),
        // The same change again, which the pull request did not bring in.
        Fact::Commit {
            repo: REPO.to_owned(),
            hash: "d3".to_owned(),
            at: At(2 * DAY),
            lines_written: 100,
            authored: is_known.then(|| author(1, "one")),
        },
        commit("b1", 3, 0),
        pull,
        merged(2, 3, "b1", &[]),
        removed("b1", "d1", 40),
        call_for(1),
        call("rebased", Tie::Commit, "", "d1"),
    ]))
}

#[test]
fn a_commit_that_was_rebased_is_of_its_pull_request() {
    let made = rebased(true);
    assert!(matches!(place_of(&made, "rebased"), Place::On(object) if object.key == "1"));
    // Two calls of $10, and 40 of its 100 lines.
    assert_eq!(losses(&made), [("1", State::Settled, 8_000_000)]);

    let made = rebased(false);
    assert_eq!(
        format!("{:?}", place_of(&made, "rebased")),
        "Outside(NoObject)"
    );
    assert_eq!(losses(&made), [("1", State::Settled, 0)]);
}

#[test]
fn a_repository_that_was_never_asked_is_not_one_without_the_object() {
    let made = drawn_up(&heard(vec![
        merged(1, 1, "a1", &[]),
        call("other", Tie::Issue, "acme/other", "1"),
        call("missing", Tie::Issue, REPO, "99"),
    ]));
    let place = |call: &str| format!("{:?}", place_of(&made, call));
    assert_eq!(place("other"), "Outside(NotHeard)");
    assert_eq!(place("missing"), "Outside(NoObject)");
}

/// While the first run goes on, nothing is said of the pull request, though later
/// runs have passed. Then the first one fails.
#[test]
fn a_run_that_goes_on_is_waited_for() {
    let run = |run: u64, branch: &str, commit: &str, day: u64, end| Run {
        repo: REPO.to_owned(),
        run,
        attempt: 1,
        branch: branch.to_owned(),
        commit: commit.to_owned(),
        at: At(day * DAY),
        end,
    };
    let passed = RunEnd::Verdict(true);
    let asked = |first| {
        checks_to_take(&[
            run(1, "feat/1", "a1", 1, first),
            run(2, "feat/1", "a1", 1, passed),
            run(3, "feat/1", "a2", 2, passed),
            run(4, "feat/2", "b1", 2, passed),
        ])
    };
    let mut book = heard(vec![merged(1, 3, "a3", &[]), merged(2, 3, "b2", &[])]);
    let mut verdicts_after = |first| {
        let taken = book.take(Intake {
            stream: Stream::Checks(REPO.to_owned()),
            heard_at: At(60 * DAY),
            facts: asked(first),
        });
        assert!(taken.conflicts.is_empty());
        let made = drawn_up(&book);
        verdicts(&made)
            .into_iter()
            .map(|(key, good)| (key.to_owned(), good))
            .collect::<Vec<_>>()
    };
    let said = |key: &str, good| (key.to_owned(), good);

    assert_eq!(verdicts_after(RunEnd::NotYet), [said("2", true)]);
    assert_eq!(
        verdicts_after(RunEnd::Verdict(false)),
        [said("1", false), said("2", true)]
    );
}

#[test]
fn an_item_that_no_fact_can_speak_to_is_refused_with_the_reason() {
    let refused = |from: &str, to: &str| {
        let items = ITEMS.replace(from, to);
        assert_ne!(items, ITEMS);
        parse_items(&items).expect_err("refused").to_string()
    };
    let merged = r#"{"happened": "merged"}"#;
    let released = refused(merged, r#"{"happened": "released"}"#);
    assert!(released.contains("Released"), "{released}");
    let reopened = refused(
        merged,
        r#"{"all": [{"happened": "merged"}, {"not": {"happened": "reopened"}}]}"#,
    );
    assert!(reopened.contains("Reopened"), "{reopened}");
    let issue = refused(r#""unit": "pull_request""#, r#""unit": "issue""#);
    assert!(issue.contains("Issue"), "{issue}");
}

/// Facts that were kept before the authors of commits were asked for.
#[test]
fn facts_without_authors_are_read_and_can_be_asked_for_again() {
    let path = directory("without-authors").join("facts.jsonl");
    let old = r#"{"v":1,"stream":{"commits":"acme/demo"},"heard_at":1,"facts":[{"fact":"commit","repo":"acme/demo","hash":"d1","at":1,"lines_written":2},{"fact":"pull","repo":"acme/demo","number":1,"opened_at":1,"updated_at":1,"branch":"feat/1","commits":["a1"],"closes":[],"end":{"merged":{"at":1,"commit":"d1"}}}]}"#;
    fs::write(&path, format!("{old}\n")).expect("a file");
    let mut store = JsonlFactStore::new(&path);
    let mut held = store.read().expect("read");
    let mut book = book_of(store.read().expect("read"));

    let author = Authored {
        at: At(1),
        subject: "one".to_owned(),
    };
    let mut told = held.remove(0);
    for fact in &mut told.facts {
        match fact {
            Fact::Commit { authored, .. } => {
                assert_eq!(*authored, None);
                *authored = Some(author.clone());
            }
            Fact::Pull { authored, .. } => {
                assert!(authored.is_empty());
                authored.insert("a1".to_owned(), author.clone());
            }
            other => panic!("not in the file: {other:?}"),
        }
    }
    let taken = book.take(told.clone());
    assert_eq!((taken.versions, taken.conflicts.len()), (2, 0));
    store.append(&taken.added).expect("kept");
    assert_eq!(store.read().expect("read again")[1], told);
    assert_eq!(book.take(told).same, 2);
}
