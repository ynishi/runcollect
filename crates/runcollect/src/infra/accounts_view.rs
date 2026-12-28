//! The accounts as JSON.
//!
//! Amounts are whole micro-USD. An object is written as `<repository>#<number>`.
//! `outside` and `shared` are what was used for no object and for several.
//! `valuation` says what a call was taken to cost, and `apart_micros` is what was
//! charged and is on no call: it is not in `total`. Amounts of two valuations are
//! not to be added up.
//! `as_of` is the moment an object was read of: nothing is known after it.

use std::collections::BTreeMap;

use runcollect_core::accounts::{Accounts, Measured, Used};
use runcollect_core::entry::{Amount, Outside};
use runcollect_core::item::Sum;
use runcollect_core::object::ObjectId;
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
    state: StateDto,
    as_of: u64,
    recognized_at: Option<u64>,
    settled_at: Option<u64>,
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

/// Write the accounts as JSON, with a line break at the end.
pub fn format_accounts_json(accounts: &Accounts) -> Result<String, serde_json::Error> {
    let statement = &accounts.statement;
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
            .map(|(id, outcome)| ObjectDto {
                object: shown(id),
                state: outcome.state.into(),
                as_of: outcome.as_of.0,
                recognized_at: outcome.recognized_at.map(|at| at.0),
                settled_at: outcome.settled_at.map(|at| at.0),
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
    };
    let mut json = serde_json::to_string_pretty(&dto)?;
    json.push('\n');
    Ok(json)
}
