//! The accounts as JSON.
//!
//! Amounts are whole micro-USD. An object is written as `<repository>#<number>`.
//! `outside` and `shared` are what was used for no object and for several.
//! `valuation` says what a call was taken to cost, and `apart_micros` is what was
//! charged and is on no call: it is not in `total`. Amounts of two valuations are
//! not to be added up.
//! `as_of` is the moment an object was read of: nothing is known after it.
//!
//! `summary` has the accounts added up, to be shown as they are:
//!
//! | Table | A row for each | Order |
//! |---|---|---|
//! | `states` | state that an object is in | settled, recognized, open, reversed, abandoned |
//! | `repos` | repository | the dearest first |
//! | `accounts` | use of the calls; `null` is where it was not said | the dearest first |
//! | `causes` | object that took from others after they were final; `null` is where it is not known | the largest loss first |
//!
//! - `on_objects`, `states`, `repos` and `objects` have the same total, each.
//! - `loss_micros` is a part of the cost, and `kept_micros` the rest of it.
//!   `late_micros` was lost after the outcome was final, and is not taken from either.
//! - `amount` of an object is `null` when no call is on it: that is no cost of 0.
//!
//! `share` is one amount as a part of another, from 0 to 1. It is `null` when the
//! other is 0, and when the two are not both amounts: a cost by a number of
//! objects is a mean, which `runchart` gives over those whose cost is known.
//!
//! `periods` has them over time, by the first day of each: `days`, `weeks` (from
//! Monday) and `months`, the earliest first. The days are cut by the clock of
//! `utc_offset`. One in which nothing went on is not there.
//!
//! - `used` is what was used in the period: `on_objects`, `shared` and `outside`.
//! - `recognized` and `settled` are the objects that first counted, or became final,
//!   in it. Their `amount` is all that was used on them, whenever that was, so it is
//!   not a part of `used`.
//! - `late_micros` is what was lost in it of outcomes that were final.
//! - Every number adds up over days. A reader that wants other periods adds up days.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use runcollect_core::accounts::{Accounts, Measured, Used};
use runcollect_core::entry::{Amount, Outside};
use runcollect_core::item::{State, Sum};
use runcollect_core::object::ObjectId;
use runcollect_core::period::{Came, Day, Flow, Step, UtcOffset, by_period};
use runcollect_core::summary::{Group, Summary, Use, summarize};
use serde::Serialize;

use super::item_file::StateDto;

/// The version of the output.
const VERSION: u32 = 1;

#[derive(Debug, Serialize)]
struct AccountsDto {
    v: u32,
    object: UsedDto,
    outcome: UsedDto,
    valuation: UsedDto,
    apart_micros: u128,
    total: AmountDto,
    shared: AmountDto,
    outside: BTreeMap<&'static str, AmountDto>,
    objects: Vec<ObjectDto>,
    lines: Vec<LineDto>,
    late: Vec<LateDto>,
    measures: Vec<MeasuredDto>,
    summary: SummaryDto,
    periods: PeriodsDto,
}

#[derive(Debug, Serialize)]
struct SummaryDto {
    on_objects: GroupDto,
    outside: AmountDto,
    allocated: PartDto,
    states: Vec<StateRowDto>,
    repos: Vec<RepoRowDto>,
    accounts: Vec<AccountRowDto>,
    causes: Vec<CauseRowDto>,
}

#[derive(Debug, Serialize)]
struct PeriodsDto {
    utc_offset: String,
    days: Vec<PeriodDto>,
    weeks: Vec<PeriodDto>,
    months: Vec<PeriodDto>,
}

#[derive(Debug, Serialize)]
struct PeriodDto {
    /// The first day, as `YYYY-MM-DD`.
    from: String,
    used: AmountDto,
    on_objects: AmountDto,
    shared: AmountDto,
    outside: AmountDto,
    recognized: CameDto,
    settled: CameDto,
    late_micros: u128,
}

#[derive(Debug, Serialize)]
struct CameDto {
    objects: u64,
    amount: AmountDto,
    kept_micros: u128,
    loss_micros: u128,
}

/// One amount as a part of another, in micro-USD.
#[derive(Debug, Serialize)]
struct PartDto {
    micros: u128,
    of_micros: u128,
    share: Option<f64>,
}

#[derive(Debug, Serialize)]
struct GroupDto {
    objects: u64,
    objects_without_calls: u64,
    amount: AmountDto,
    /// The cost as a part of the total.
    share: Option<f64>,
    kept_micros: u128,
    loss_micros: u128,
    late_micros: u128,
}

#[derive(Debug, Serialize)]
struct StateRowDto {
    state: StateDto,
    #[serde(flatten)]
    group: GroupDto,
}

#[derive(Debug, Serialize)]
struct RepoRowDto {
    repo: String,
    #[serde(flatten)]
    group: GroupDto,
}

#[derive(Debug, Serialize)]
struct AccountRowDto {
    account: Option<String>,
    objects: u64,
    amount: AmountDto,
    /// The cost as a part of what is on objects.
    share: Option<f64>,
    loss_micros: u128,
}

#[derive(Debug, Serialize)]
struct CauseRowDto {
    by: Option<String>,
    objects: u64,
    loss_micros: u128,
    first_at: u64,
    last_at: u64,
}

#[derive(Debug, Serialize)]
struct UsedDto {
    id: String,
    name: String,
    version: usize,
}

#[derive(Debug, Serialize)]
struct AmountDto {
    micros: u128,
    calls: u64,
    unpriced_calls: u64,
}

#[derive(Debug, Serialize)]
struct ObjectDto {
    object: String,
    repo: String,
    state: StateDto,
    as_of: u64,
    recognized_at: Option<u64>,
    settled_at: Option<u64>,
    amount: Option<AmountDto>,
    loss_micros: u128,
    late_micros: u128,
}

#[derive(Debug, Serialize)]
struct LineDto {
    object: String,
    account: Option<String>,
    state: StateDto,
    amount: AmountDto,
    loss_micros: u128,
}

#[derive(Debug, Serialize)]
struct LateDto {
    at: u64,
    object: String,
    by: Option<String>,
    loss_micros: u128,
}

#[derive(Debug, Serialize)]
struct MeasuredDto {
    item: UsedDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    ratio: Option<RatioDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdicts: Option<BTreeMap<String, bool>>,
}

#[derive(Debug, Serialize)]
struct RatioDto {
    over: u128,
    over_is: &'static str,
    under: u128,
    under_is: &'static str,
    share: Option<f64>,
    unpriced_calls: u64,
    objects_without_calls: u64,
}

impl From<&Used> for UsedDto {
    fn from(used: &Used) -> Self {
        Self {
            id: used.id.0.clone(),
            name: used.name.clone(),
            version: used.version,
        }
    }
}

impl From<Amount> for AmountDto {
    fn from(amount: Amount) -> Self {
        Self {
            micros: amount.micros,
            calls: amount.calls,
            unpriced_calls: amount.unpriced,
        }
    }
}

/// An object as every output names it.
pub(super) fn shown(id: &ObjectId) -> String {
    format!("{}#{}", id.repo, id.key)
}

fn why(outside: Outside) -> &'static str {
    match outside {
        Outside::NoMark => "no_mark",
        Outside::NoObject => "no_object",
        Outside::NotHeard => "not_heard",
        Outside::ByHand => "by_hand",
    }
}

/// What a number of a ratio is: micro-USD for `cost` and `kept`, objects for
/// `count`.
fn sum(sum: Sum) -> &'static str {
    match sum {
        Sum::Cost => "cost",
        Sum::Kept => "kept",
        Sum::Count => "count",
    }
}

/// `part` of `whole`, from 0 to 1.
fn share(part: u128, whole: u128) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

fn group(group: &Group, total: u128) -> GroupDto {
    GroupDto {
        objects: group.objects,
        objects_without_calls: group.objects_without_calls,
        amount: group.amount.into(),
        share: share(group.amount.micros, total),
        kept_micros: group.kept_micros(),
        loss_micros: group.loss_micros,
        late_micros: group.late_micros,
    }
}

fn account_row(account: Option<String>, one: &Use, on_objects: u128) -> AccountRowDto {
    AccountRowDto {
        account,
        objects: one.objects,
        amount: one.amount.into(),
        share: share(one.amount.micros, on_objects),
        loss_micros: one.loss_micros,
    }
}

/// The states, those that count first.
const STATES: [State; 5] = [
    State::Settled,
    State::Recognized,
    State::Open,
    State::Reversed,
    State::Abandoned,
];

fn summary(sums: &Summary, total: u128) -> SummaryDto {
    // Rows of the same amount stay in the order of their names.
    let mut repos: Vec<RepoRowDto> = sums
        .repos
        .iter()
        .map(|(repo, one)| RepoRowDto {
            repo: repo.clone(),
            group: group(one, total),
        })
        .collect();
    repos.sort_by_key(|row| Reverse(row.group.amount.micros));
    let mut accounts: Vec<AccountRowDto> = sums
        .accounts
        .iter()
        .map(|(account, one)| {
            let account = account.as_ref().map(|account| account.0.clone());
            account_row(account, one, sums.on_objects.amount.micros)
        })
        .collect();
    accounts.sort_by_key(|row| Reverse(row.amount.micros));
    let mut causes: Vec<CauseRowDto> = sums
        .causes
        .iter()
        .map(|(by, cause)| CauseRowDto {
            by: by.as_ref().map(shown),
            objects: cause.objects,
            loss_micros: cause.loss_micros,
            first_at: cause.first.0,
            last_at: cause.last.0,
        })
        .collect();
    causes.sort_by_key(|row| Reverse(row.loss_micros));
    SummaryDto {
        on_objects: group(&sums.on_objects, total),
        outside: sums.outside.into(),
        allocated: PartDto {
            micros: sums.allocated_micros,
            of_micros: total,
            share: share(sums.allocated_micros, total),
        },
        states: STATES
            .into_iter()
            .filter_map(|state| {
                let one = sums.states.get(&state)?;
                Some(StateRowDto {
                    state: state.into(),
                    group: group(one, total),
                })
            })
            .collect(),
        repos,
        accounts,
        causes,
    }
}

fn came(came: &Came) -> CameDto {
    CameDto {
        objects: came.objects,
        amount: came.amount.into(),
        kept_micros: came.amount.micros - came.loss_micros,
        loss_micros: came.loss_micros,
    }
}

fn period((from, flow): (Day, Flow)) -> PeriodDto {
    let (year, month, day) = from.date();
    PeriodDto {
        from: format!("{year:04}-{month:02}-{day:02}"),
        used: flow.used().into(),
        on_objects: flow.on_objects.into(),
        shared: flow.shared.into(),
        outside: flow.outside.into(),
        recognized: came(&flow.recognized),
        settled: came(&flow.settled),
        late_micros: flow.late_micros,
    }
}

/// Write the accounts as JSON, with a line break at the end. The days of `periods`
/// are cut by the clock of `offset`.
pub fn format_accounts_json(
    accounts: &Accounts,
    offset: UtcOffset,
) -> Result<String, serde_json::Error> {
    let statement = &accounts.statement;
    let sums = summarize(statement);
    let periods = |step| {
        let Accounts {
            entries, outcomes, ..
        } = accounts;
        by_period(entries, outcomes, statement, &sums.objects, offset, step)
            .into_iter()
            .map(period)
            .collect()
    };
    let dto = AccountsDto {
        v: VERSION,
        object: (&accounts.object).into(),
        outcome: (&accounts.outcome).into(),
        valuation: (&accounts.valuation).into(),
        apart_micros: accounts.apart,
        total: statement.total.into(),
        shared: statement.shared.into(),
        outside: statement
            .outside
            .iter()
            .map(|(outside, amount)| (why(*outside), (*amount).into()))
            .collect(),
        objects: accounts
            .outcomes
            .iter()
            .map(|(id, outcome)| {
                let one = sums.objects.get(id).copied().unwrap_or_default();
                ObjectDto {
                    object: shown(id),
                    repo: id.repo.clone(),
                    state: outcome.state.into(),
                    as_of: outcome.as_of.0,
                    recognized_at: outcome.recognized_at.map(|at| at.0),
                    settled_at: outcome.settled_at.map(|at| at.0),
                    amount: (one.amount.calls > 0).then(|| one.amount.into()),
                    loss_micros: one.loss_micros,
                    late_micros: one.late_micros,
                }
            })
            .collect(),
        lines: statement
            .lines
            .iter()
            .map(|line| LineDto {
                object: shown(&line.object),
                account: line.account.as_ref().map(|account| account.0.clone()),
                state: line.state.into(),
                amount: line.amount.into(),
                loss_micros: line.loss_micros,
            })
            .collect(),
        late: statement
            .late
            .iter()
            .map(|late| LateDto {
                at: late.at.0,
                object: shown(&late.object),
                by: late.by.as_ref().map(shown),
                loss_micros: late.loss_micros,
            })
            .collect(),
        measures: accounts
            .measures
            .iter()
            .map(|(used, measured)| {
                let (ratio, verdicts) = match measured {
                    Measured::Ratio(figure) => {
                        let ratio = RatioDto {
                            over: figure.over,
                            over_is: sum(figure.over_is),
                            under: figure.under,
                            under_is: sum(figure.under_is),
                            share: (figure.over_is != Sum::Count && figure.under_is != Sum::Count)
                                .then(|| share(figure.over, figure.under))
                                .flatten(),
                            unpriced_calls: figure.unpriced_calls,
                            objects_without_calls: figure.objects_without_calls,
                        };
                        (Some(ratio), None)
                    }
                    Measured::Verdicts(verdicts) => {
                        let verdicts = verdicts
                            .iter()
                            .map(|(id, is_good)| (shown(id), *is_good))
                            .collect();
                        (None, Some(verdicts))
                    }
                };
                MeasuredDto {
                    item: used.into(),
                    ratio,
                    verdicts,
                }
            })
            .collect(),
        summary: summary(&sums, statement.total.micros),
        periods: PeriodsDto {
            utc_offset: offset.shown(),
            days: periods(Step::Day),
            weeks: periods(Step::Week),
            months: periods(Step::Month),
        },
    };
    let mut json = serde_json::to_string_pretty(&dto)?;
    json.push('\n');
    Ok(json)
}
