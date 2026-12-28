//! From ledgers and kept facts to the accounts.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use runcollect::accounts::{Accounts, Measured, Reading, draw_up};
use runcollect::app::{FactStore, book_of};
use runcollect::entry::{MoveBook, Place};
use runcollect::fact::{Fact, Intake, PullEnd, Stream};
use runcollect::infra::{
    JsonlFactStore, format_accounts_json, format_samples_jsonl, parse_items, read_ledgers,
};
use runcollect::item::{ItemId, State};
use runcollect::object::At;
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
    let rows = [
        call("first", 2, r#""worktree":"login","branch":"feat/other""#),
        call("between", 6, r#""worktree":"login","branch":"feat/login""#),
        call("after", 9, r#""worktree":"login","branch":null"#),
        call("branch", 9, r#""worktree":null,"branch":"feat/other""#),
        call("main", 9, r#""worktree":null,"branch":"main""#),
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
            other => format!("{other:?}"),
        }
    };
    assert_eq!(
        ["first", "between", "after", "branch", "main"].map(place),
        ["1", "2", "Outside(NoObject)", "3", "Outside(NoObject)"]
    );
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
    assert!(
        format_accounts_json(&accounts)
            .expect("JSON")
            .contains("acme/demo#5")
    );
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
