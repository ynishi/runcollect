//! What was charged for periods, as a JSON file.
//!
//! ```json
//! [{"from": "2026-01-01T00:00:00Z", "until": "2026-02-01T00:00:00Z",
//!   "models": ["claude-"], "usd": 200}]
//! ```
//!
//! A charge is for the calls from `from` up to `until`, that moment not included,
//! of the models whose names begin with one of `models`. Without `models` it is
//! for every call.

use std::fs;
use std::path::Path;

use runcollect_core::app::AppError;
use runcollect_core::object::At;
use runcollect_core::price::usd_to_micros;
use runcollect_core::valuation::Charge;
use serde::Deserialize;

use super::token_source::parse_rfc3339_unix;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChargeDto {
    from: String,
    until: String,
    #[serde(default)]
    models: Vec<String>,
    usd: f64,
}

/// Read the charges of the file `path`.
pub fn read_charges(path: &Path) -> Result<Vec<Charge>, AppError> {
    let wrong =
        |what: String| AppError::FactStore(format!("invalid charges {}: {what}", path.display()));
    let json = fs::read_to_string(path).map_err(|err| wrong(err.to_string()))?;
    let charges: Vec<ChargeDto> =
        serde_json::from_str(&json).map_err(|err| wrong(err.to_string()))?;
    charges
        .into_iter()
        .map(|charge| {
            let time = |text: &str| {
                parse_rfc3339_unix(text)
                    .map(At)
                    .ok_or_else(|| wrong(format!("`{text}` is not a time")))
            };
            let (from, until) = (time(&charge.from)?, time(&charge.until)?);
            if from >= until {
                return Err(wrong(format!(
                    "`{}` is not after `{}`",
                    charge.until, charge.from
                )));
            }
            let micros = usd_to_micros(charge.usd)
                .ok_or_else(|| wrong(format!("{} is not an amount of 0 or more", charge.usd)))?;
            Ok(Charge {
                from,
                until,
                models: charge.models,
                micros,
            })
        })
        .collect()
}
