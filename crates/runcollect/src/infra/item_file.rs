//! The management items as a JSON file: an array of registrations, in the order
//! they were made. Another entry with the same `id` is the next version of the
//! item, and an entry with `"retired": true` takes it out of use.
//!
//! ```json
//! [
//!   {"id": "pr", "name": "Pull request", "at": "2026-01-01T00:00:00Z",
//!    "object": {"unit": "pull_request", "ties": ["commit", "pull_request", "worktree", "branch"]}},
//!   {"id": "delivery", "name": "Delivery", "at": "2026-01-01T00:00:00Z",
//!    "outcome": {"of": "pr",
//!                "recognize": {"happened": "merged"},
//!                "settle": {"days_since": ["merged", 7]},
//!                "reverse": {"happened": "reverted"},
//!                "abandon": {"happened": "closed"},
//!                "loss": "lines_removed"}},
//!   {"id": "cost", "name": "Cost of a delivery", "at": "2026-01-01T00:00:00Z",
//!    "measure": {"of": "delivery",
//!                "ratio": {"over": {"cost": ["recognized", "settled"]},
//!                          "under": {"count": ["recognized", "settled"]}}}},
//!   {"id": "performance", "name": "At list prices", "at": "2026-01-01T00:00:00Z",
//!    "valuation": {"priced": "list"}},
//!   {"id": "paid", "name": "The fee, given to the calls", "at": "2026-01-01T00:00:00Z",
//!    "valuation": {"apportioned": "list"}},
//!   {"id": "paid-apart", "name": "The fee in one sum", "at": "2026-01-01T00:00:00Z",
//!    "valuation": "apart"}
//! ]
//! ```
//!
//! A tie is `commit`, `pull_request`, `issue`, `worktree`, `branch` or
//! `next_commit`; the first that leads to an object decides. The lines a valuation
//! can read are those the ledger has, such as `reported` and `list`.
//!
//! A condition is `{"happened": <event>}`, `{"days_since": [<event>, <days>]}`,
//! `{"first_is": [<event>, [<other events>]]}`, `{"all": […]}`, `{"any": […]}` or
//! `{"not": …}`. An event is `opened`, `merged`, `closed`, `checks_passed`,
//! `checks_failed`, `reverted`, `restored` or `lines_removed`.
//!
//! Every entry goes through [`ItemBook::register`], and one that is refused is an
//! error. So is one that speaks of something no fact tells of ([`NoSource`]): the
//! events `reopened` and `released`, and the units `issue`, `commit` and
//! `release`. With it an object could stay open for ever. Take that event out of
//! the condition, or give `pull_request` as the unit.

use std::fs;
use std::path::Path;

use runcollect_core::app::AppError;
use runcollect_core::gather::{NoSource, without_source};
use runcollect_core::item::{
    Condition, Definition, ItemBook, ItemId, ItemVersion, LineId, LossBasis, Measure, MeasureItem,
    ObjectItem, OutcomeItem, Quantity, State, Sum, Valuation,
};
use runcollect_core::object::{At, EventKind, Unit};
use serde::{Deserialize, Serialize};

use super::fact_store::TieDto;
use super::token_source::parse_rfc3339_unix;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryDto {
    id: String,
    #[serde(default)]
    name: String,
    at: Option<String>,
    #[serde(default)]
    retired: bool,
    object: Option<ObjectDto>,
    outcome: Option<OutcomeDto>,
    measure: Option<MeasureDto>,
    valuation: Option<ValuationDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ValuationDto {
    Priced(String),
    Apportioned(String),
    Apart,
}

impl From<ValuationDto> for Valuation {
    fn from(valuation: ValuationDto) -> Self {
        match valuation {
            ValuationDto::Priced(line) => Self::Priced(LineId(line)),
            ValuationDto::Apportioned(line) => Self::Apportioned(LineId(line)),
            ValuationDto::Apart => Self::Apart,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UnitDto {
    PullRequest,
    Issue,
    Commit,
    Release,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectDto {
    unit: UnitDto,
    ties: Vec<TieDto>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EventDto {
    Opened,
    Merged,
    Closed,
    Reopened,
    ChecksPassed,
    ChecksFailed,
    Reverted,
    Restored,
    LinesRemoved,
    Released,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConditionDto {
    Happened(EventDto),
    DaysSince(EventDto, u32),
    FirstIs(EventDto, Vec<EventDto>),
    All(Vec<ConditionDto>),
    Any(Vec<ConditionDto>),
    Not(Box<ConditionDto>),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LossDto {
    ReversalOnly,
    LinesRemoved,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomeDto {
    of: String,
    recognize: ConditionDto,
    settle: ConditionDto,
    reverse: ConditionDto,
    abandon: ConditionDto,
    loss: LossDto,
}

/// A [`State`] as it is written.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StateDto {
    Open,
    Recognized,
    Settled,
    Reversed,
    Abandoned,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QuantityDto {
    Cost(Vec<StateDto>),
    Kept(Vec<StateDto>),
    Count(Vec<StateDto>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasureDto {
    of: String,
    ratio: Option<RatioDto>,
    verdict: Option<VerdictDto>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RatioDto {
    over: QuantityDto,
    under: QuantityDto,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerdictDto {
    judged: ConditionDto,
    good: ConditionDto,
}

impl From<UnitDto> for Unit {
    fn from(unit: UnitDto) -> Self {
        match unit {
            UnitDto::PullRequest => Self::PullRequest,
            UnitDto::Issue => Self::Issue,
            UnitDto::Commit => Self::Commit,
            UnitDto::Release => Self::Release,
        }
    }
}

impl From<EventDto> for EventKind {
    fn from(event: EventDto) -> Self {
        match event {
            EventDto::Opened => Self::Opened,
            EventDto::Merged => Self::Merged,
            EventDto::Closed => Self::Closed,
            EventDto::Reopened => Self::Reopened,
            EventDto::ChecksPassed => Self::ChecksPassed,
            EventDto::ChecksFailed => Self::ChecksFailed,
            EventDto::Reverted => Self::Reverted,
            EventDto::Restored => Self::Restored,
            EventDto::LinesRemoved => Self::LinesRemoved,
            EventDto::Released => Self::Released,
        }
    }
}

impl From<ConditionDto> for Condition {
    fn from(condition: ConditionDto) -> Self {
        let all = |parts: Vec<ConditionDto>| parts.into_iter().map(Self::from).collect();
        match condition {
            ConditionDto::Happened(event) => Self::Happened(event.into()),
            ConditionDto::DaysSince(event, days) => Self::DaysSince(event.into(), days),
            ConditionDto::FirstIs(event, others) => Self::FirstIs(
                event.into(),
                others.into_iter().map(EventKind::from).collect(),
            ),
            ConditionDto::All(parts) => Self::All(all(parts)),
            ConditionDto::Any(parts) => Self::Any(all(parts)),
            ConditionDto::Not(part) => Self::Not(Box::new((*part).into())),
        }
    }
}

impl From<StateDto> for State {
    fn from(state: StateDto) -> Self {
        match state {
            StateDto::Open => Self::Open,
            StateDto::Recognized => Self::Recognized,
            StateDto::Settled => Self::Settled,
            StateDto::Reversed => Self::Reversed,
            StateDto::Abandoned => Self::Abandoned,
        }
    }
}

impl From<State> for StateDto {
    fn from(state: State) -> Self {
        match state {
            State::Open => Self::Open,
            State::Recognized => Self::Recognized,
            State::Settled => Self::Settled,
            State::Reversed => Self::Reversed,
            State::Abandoned => Self::Abandoned,
        }
    }
}

impl From<QuantityDto> for Quantity {
    fn from(quantity: QuantityDto) -> Self {
        let (sum, states) = match quantity {
            QuantityDto::Cost(states) => (Sum::Cost, states),
            QuantityDto::Kept(states) => (Sum::Kept, states),
            QuantityDto::Count(states) => (Sum::Count, states),
        };
        Self {
            sum,
            states: states.into_iter().map(State::from).collect(),
        }
    }
}

impl MeasureDto {
    fn into_item(self) -> Option<MeasureItem> {
        let measure = match (self.ratio, self.verdict) {
            (Some(ratio), None) => Measure::Ratio {
                over: ratio.over.into(),
                under: ratio.under.into(),
            },
            (None, Some(verdict)) => Measure::Verdict {
                judged: verdict.judged.into(),
                good: verdict.good.into(),
            },
            _ => return None,
        };
        Some(MeasureItem {
            of: ItemId(self.of),
            measure,
        })
    }
}

impl From<OutcomeDto> for OutcomeItem {
    fn from(outcome: OutcomeDto) -> Self {
        Self {
            of: ItemId(outcome.of),
            recognize: outcome.recognize.into(),
            settle: outcome.settle.into(),
            reverse: outcome.reverse.into(),
            abandon: outcome.abandon.into(),
            loss: match outcome.loss {
                LossDto::ReversalOnly => LossBasis::ReversalOnly,
                LossDto::LinesRemoved => LossBasis::LinesRemoved,
            },
        }
    }
}

/// Register every entry of `json` in a new book.
pub fn parse_items(json: &str) -> Result<ItemBook, AppError> {
    let entries: Vec<EntryDto> = serde_json::from_str(json)
        .map_err(|err| AppError::FactStore(format!("invalid items: {err}")))?;
    let mut book = ItemBook::default();
    for entry in entries {
        let id = ItemId(entry.id);
        let wrong = |what: String| AppError::FactStore(format!("item `{}`: {what}", id.0));
        let definition = match (entry.object, entry.outcome, entry.measure, entry.valuation) {
            (None, None, None, None) if entry.retired => {
                book.retire(&id)
                    .map_err(|why| wrong(format!("not retired: {why:?}")))?;
                continue;
            }
            (Some(object), None, None, None) => Definition::Object(ObjectItem {
                unit: object.unit.into(),
                ties: object.ties.into_iter().map(Into::into).collect(),
            }),
            (None, Some(outcome), None, None) => Definition::Outcome(outcome.into()),
            (None, None, None, Some(valuation)) => Definition::Valuation(valuation.into()),
            (None, None, Some(measure), None) => Definition::Measure(
                measure
                    .into_item()
                    .ok_or_else(|| wrong("give one of `ratio` and `verdict`".to_string()))?,
            ),
            _ => {
                return Err(wrong(
                    "give one of `object`, `outcome`, `measure` and `valuation`, or `retired` alone".to_string(),
                ));
            }
        };
        if let Some(what) = without_source(&definition) {
            return Err(wrong(match what {
                NoSource::Unit(unit) => format!("no facts are kept of the unit {unit:?}"),
                NoSource::Event(kind) => format!("no fact says that {kind:?} happened"),
            }));
        }
        let at = entry
            .at
            .as_deref()
            .and_then(parse_rfc3339_unix)
            .ok_or_else(|| wrong("`at` is not a time".to_string()))?;
        let version = ItemVersion {
            name: entry.name,
            definition,
            at: At(at),
        };
        book.register(id.clone(), version)
            .map_err(|why| wrong(format!("not registered: {why:?}")))?;
    }
    Ok(book)
}

/// Register every entry of the file `path` in a new book.
pub fn read_items(path: &Path) -> Result<ItemBook, AppError> {
    let json = fs::read_to_string(path)
        .map_err(|err| AppError::FactStore(format!("failed to read {}: {err}", path.display())))?;
    parse_items(&json)
}
