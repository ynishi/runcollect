//! The samples of the accounts as records of `runchart` (JSON Lines, version 1).
//!
//! ```text
//! {"v":1,"kind":"trial","id":"acme/demo#5","unit":"acme/demo#5","cell":"delivery","at":…,
//!  "conditions":{"repo":"acme/demo","state":"settled"},"cost":1.25,"values":{"lost":0.1,"lost_late":0}}
//! {"v":1,"kind":"judgement","lens":"first-checks","unit":"acme/demo#5","verdict":"good","at":…}
//! ```
//!
//! - There is one trial for each object that counted as an outcome, at the time it
//!   first did. `cell` is the outcome item, and `lens` a measure item.
//! - `lost` is the part of the cost that was lost by the time the outcome was final,
//!   and `lost_late` what was lost after that.
//! - An object whose cost is not known says why (`absent`), and is not one of 0.
//! - Amounts are in USD: the whole micro-USD divided by a million, not rounded.

use std::collections::BTreeMap;

use runcollect_core::accounts::Accounts;
use runcollect_core::sample::{Unknown, samples};
use serde::Serialize;

use super::accounts_view::shown;
use super::dto::format_unix_rfc3339;
use super::item_file::StateDto;

/// The version of the records of `runchart`.
const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(untagged)]
enum ValueDto {
    Usd(f64),
    Absent { absent: &'static str },
}

#[derive(Debug, Serialize)]
struct ConditionsDto<'a> {
    repo: &'a str,
    state: StateDto,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RecordDto<'a> {
    Trial {
        v: u32,
        id: &'a str,
        unit: &'a str,
        cell: &'a str,
        at: &'a str,
        conditions: ConditionsDto<'a>,
        cost: ValueDto,
        values: BTreeMap<&'static str, ValueDto>,
    },
    Judgement {
        v: u32,
        lens: &'a str,
        unit: &'a str,
        verdict: &'static str,
        at: &'a str,
    },
}

/// Write the samples of the accounts as records of `runchart`.
pub fn format_samples_jsonl(accounts: &Accounts) -> Result<String, serde_json::Error> {
    let usd = |micros: u128| ValueDto::Usd(micros as f64 / 1_000_000.0);
    let mut out = String::new();
    let mut put = |record: &RecordDto<'_>| -> Result<(), serde_json::Error> {
        out.push_str(&serde_json::to_string(record)?);
        out.push('\n');
        Ok(())
    };
    for sample in samples(accounts) {
        let unit = shown(&sample.object);
        let at = format_unix_rfc3339(sample.at.0);
        let (cost, lost, lost_late) = match sample.costs {
            Ok(costs) => (usd(costs.cost), usd(costs.lost), usd(costs.lost_late)),
            Err(why) => {
                let absent = ValueDto::Absent {
                    absent: match why {
                        Unknown::NoCall => "no call is on it",
                        Unknown::Unpriced => "a call on it has no amount",
                    },
                };
                (absent, absent, absent)
            }
        };
        put(&RecordDto::Trial {
            v: VERSION,
            id: &unit,
            unit: &unit,
            cell: &accounts.outcome.id.0,
            at: &at,
            conditions: ConditionsDto {
                repo: &sample.object.repo,
                state: sample.state.into(),
            },
            cost,
            values: BTreeMap::from([("lost", lost), ("lost_late", lost_late)]),
        })?;
        for (lens, is_good) in &sample.verdicts {
            put(&RecordDto::Judgement {
                v: VERSION,
                lens: &lens.0,
                unit: &unit,
                verdict: if *is_good { "good" } else { "bad" },
                at: &at,
            })?;
        }
    }
    Ok(out)
}
