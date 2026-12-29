//! JSONL adapter implementing [`runcollect_core::app::TokenSource`].
//!
//! ```text
//! ledger 1 ──┐
//! ledger 2 ──┼──> one row per call ──> cost: written, or tokens × price, or none ──> UnattributedRow
//! ...      ──┘    (a call twice is                       ▲
//!                  an error)                       PriceTable
//! ```
//!
//! # Cost of a row
//!
//! The first of these that the row or the price table gives:
//!
//! 1. `cost_micros`, whole micro-USD;
//! 2. `cost_usd`, USD;
//! 3. `reported_cost`, USD, a number or a string such as `"$0.0125"`;
//! 4. the tokens of the row times the price of its model;
//! 5. none.
//!
//! A cost of `0` is a cost, and the price table does not replace it. A field
//! that is `null` is not written. [`runcollect_core::price`] decides which price
//! holds for a model and what the tokens cost; where that is rounded is in the
//! "Rounding" section of the crate doc.
//!
//! # Errors
//!
//! Each says the line and the file.
//!
//! - A cost or a number of tokens that is negative, not finite or not a number,
//!   or a number of tokens that is not whole: correct the row, or write `null`
//!   when it is not known. It is not read as "none", nor as 0.
//! - `cache_write_split.one_hour` larger than `cache_write`: the first is a
//!   part of the second.
//! - An id of a call that is not a string. The row is not read as one with no
//!   id, since the same call could then be counted twice.
//! - A call that is in the ledgers twice: a ledger was given twice, or two
//!   ledgers overlap. Counting it twice would be wrong, and so would choosing.
//! - An invalid price table: a price of a model is missing, is not a number of 0
//!   or more, or has a name that is not known, or the version is empty.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use runcollect_core::app::{AppError, PricedRows, TokenSource};
use runcollect_core::domain::{CommitHash, RepoName, UnattributedRow, WorkMarks};
use runcollect_core::item::LineId;
use runcollect_core::price::{ModelPrice, PriceTable, TokenCounts, row_cost_micros, usd_to_micros};
use serde::Deserialize;
use serde_json::{Map, Value};

/// Serde representation of [`ModelPrice`]. A misspelt name of a price is an
/// error, or else the other price would be used for it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelPriceDto {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    cache_write_1h: Option<f64>,
}

impl From<ModelPriceDto> for ModelPrice {
    fn from(v: ModelPriceDto) -> Self {
        Self {
            input: v.input,
            output: v.output,
            cache_read: v.cache_read,
            cache_write: v.cache_write,
            cache_write_1h: v.cache_write_1h,
        }
    }
}

/// Parse a JSON price table: either
/// `{"version": "<version>", "models": {"<model>": {...}}}`, where
/// `version` is optional, or the map of models alone, which has no version.
///
/// It is the first when `models` is an object, and what is wrong in it is
/// then an error. A model needs `input`, `output`, `cache_read` and
/// `cache_write`; `cache_write_1h` is optional. Any other field of a model is an
/// error, and so is a version with nothing in it.
///
/// The prices of `<model>` also hold for `<model>` with a date at its end, `-`
/// and 8 digits, and for no other name ([`PriceTable::key_of`]).
pub fn parse_price_table(json: &str) -> Result<PriceTable, AppError> {
    let invalid = |what: String| AppError::TokenSource(format!("invalid price table: {what}"));
    let value: Value = serde_json::from_str(json).map_err(|err| invalid(err.to_string()))?;
    let Some(obj) = value.as_object() else {
        return Err(invalid("it is not a JSON object".to_string()));
    };
    let (version, entries) = match obj.get("models") {
        Some(Value::Object(entries)) => {
            let version = match obj.get("version") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(other) => {
                    return Err(invalid(format!("`version` is not a string: {other}")));
                }
            };
            (version, entries)
        }
        _ => (None, obj),
    };
    let mut models = HashMap::with_capacity(entries.len());
    for (model, entry) in entries {
        let price = ModelPriceDto::deserialize(entry)
            .map_err(|err| invalid(format!("model `{model}`: {err}")))?;
        models.insert(model.clone(), ModelPrice::from(price));
    }
    PriceTable::new(version, models).map_err(|err| invalid(err.to_string()))
}

/// Load a price table ([`parse_price_table`]) from a JSON file on disk.
pub fn read_price_table(path: &Path) -> Result<PriceTable, AppError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        AppError::TokenSource(format!(
            "failed to read price table {}: {err}",
            path.display()
        ))
    })?;
    parse_price_table(&raw)
}

/// Reads `tokenprobe`-style JSONL ledgers into linear [`UnattributedRow`]s.
///
/// Supports both the native `tokenprobe rows` JSONL schema (including header
/// lines, `"row": "call"` filtering, structured `account` / `tokens` objects,
/// `reported_cost` strings, and RFC 3339 `at` timestamps) and the simplified
/// flat JSONL schema.
///
/// A `tokenprobe_rows` header must say `version` 1 and be the only one in the
/// file. A file with a header must also stop at its `end` line, without which
/// not every row arrived. A file with no header is read as it is, and a field
/// `end` in it means nothing.
///
/// A call is identified by `call_id`, `call` or `id`, a string, and the same one
/// twice is an error, in one ledger or over several. A row with none of them is
/// identified by its ledger and line.
///
/// An element of `tags` is a string, or an object with a string `tag`. The tags
/// `#commit:<hash>`, `#repo:<owner/name>`, `#issue:<n>` and `#pr:<n>`, and the
/// field `explicit_work_unit` (the key of a work unit), mark the work a row was
/// for. The key is tried first, then the commits, then `#issue` and `#pr`,
/// which count only when the row names exactly one repository. A row that no
/// mark places is placed by time, only among the work of the repositories its
/// `#repo` tags name.
/// [`attribute_row_with_lookback`](runcollect_core::domain::attribute_row_with_lookback)
/// states the full order.
#[derive(Debug, Clone)]
pub struct JsonlTokenSource {
    paths: Vec<PathBuf>,
    prices: Option<PriceTable>,
}

impl JsonlTokenSource {
    /// Create a token source reading the ledgers `paths` in this order. With
    /// none, it has no rows.
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            prices: None,
        }
    }

    /// Configure a [`PriceTable`] that gives the cost of the rows in which none
    /// is written.
    pub fn with_prices(mut self, prices: PriceTable) -> Self {
        self.prices = Some(prices);
        self
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Parse an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+HH:MM|-HH:MM)`)
/// into Unix seconds since `1970-01-01T00:00:00Z`.
pub fn parse_rfc3339_unix(input: &str) -> Option<u64> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let clamped_second = second.min(59);

    let mut pos = 19;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == frac_start {
            return None;
        }
    }

    let tz = s.get(pos..)?;
    let offset_secs: i64 = if tz == "Z" || tz == "z" {
        0
    } else {
        let tz_bytes = tz.as_bytes();
        if tz_bytes.len() != 6 || tz_bytes[3] != b':' {
            return None;
        }
        let sign: i64 = match tz_bytes[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz_hour: i64 = tz.get(1..3)?.parse().ok()?;
        let tz_min: i64 = tz.get(4..6)?.parse().ok()?;
        if !(0..=23).contains(&tz_hour) || !(0..=59).contains(&tz_min) {
            return None;
        }
        sign * (tz_hour * 3_600 + tz_min * 60)
    };

    let days = days_from_civil(year, month, day);
    let unix_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(clamped_second))?
        .checked_sub(offset_secs)?;
    u64::try_from(unix_secs).ok()
}

/// How far the output of `tokenprobe rows` has been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    /// No header so far: plain lines, with nothing to say where they stop.
    Plain,
    /// After the header, before the `end` line.
    Open,
    /// After the `end` line.
    Ended,
}

/// The tags of a row: each element of `tags` is a string, or an object with a
/// string `tag`. A missing or null `tags` is no tag.
pub(super) fn parse_tags(
    obj: &Map<String, Value>,
    line_no: usize,
    path: &Path,
) -> Result<Vec<String>, AppError> {
    let items = match obj.get("tags") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(AppError::TokenSource(format!(
                "`tags` is not an array on line {line_no} of {}",
                path.display()
            )));
        }
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .or_else(|| item.get("tag").and_then(Value::as_str))
                .map(ToString::to_string)
                .ok_or_else(|| {
                    AppError::TokenSource(format!(
                        "an element of `tags` is neither a string nor an object with a string \
                         `tag` on line {line_no} of {}",
                        path.display()
                    ))
                })
        })
        .collect()
}

/// The non-empty value of `tag` when it starts with `prefix`.
pub(super) fn tag_value<'a>(tag: &'a str, prefix: &str) -> Option<&'a str> {
    tag.trim()
        .strip_prefix(prefix)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The tags of a row that a person or an agent gave. One that rests on the `work` of the
/// row alone is the ledger's own.
pub(super) fn given_tags(obj: &Map<String, Value>) -> impl Iterator<Item = &str> {
    let is_given = |tag: &&Value| match tag.get("from").and_then(Value::as_array) {
        Some(from) => from.is_empty() || from.iter().any(|one| one.get("work").is_none()),
        None => true,
    };
    let tags = obj.get("tags").and_then(Value::as_array);
    tags.into_iter()
        .flatten()
        .filter(is_given)
        .filter_map(|tag| tag.as_str().or_else(|| tag.get("tag")?.as_str()))
}

/// What the tags say about the work a row was for. Tags are the user's own
/// words: another tag, or a value that is not a hash or a number, is no mark.
///
/// The repositories are those of the tags a person or an agent gave, and the one the
/// ledger gives itself only when there is none of these.
fn work_marks(obj: &Map<String, Value>, tags: &[String]) -> WorkMarks {
    let mut marks = WorkMarks::default();
    let is_said = given_tags(obj).any(|tag| tag_value(tag, "#repo:").is_some());
    let is_repo = |tag: &&str| tag_value(tag, "#repo:").is_some();
    let of_others = tags
        .iter()
        .map(String::as_str)
        .filter(|tag| !(is_said && is_repo(tag)));
    let of_a_person = given_tags(obj).filter(|tag| is_said && is_repo(tag));
    for tag in of_others.chain(of_a_person) {
        if let Some(hash) = tag_value(tag, "#commit:") {
            marks.commits.extend(CommitHash::parse(hash));
        } else if let Some(repo) = tag_value(tag, "#repo:") {
            marks.repos.extend(RepoName::parse(repo));
        } else if let Some(number) = tag_value(tag, "#issue:").or_else(|| tag_value(tag, "#pr:"))
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            marks.numbers.push(number.to_string());
        }
    }
    marks
}

/// The id of the call, or `None` when the row has none. The error says what is
/// wrong, without the line.
pub(super) fn parse_call_id(obj: &Map<String, Value>) -> Result<Option<String>, String> {
    for key in ["call_id", "call", "id"] {
        let id = match obj.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(id)) => id.trim(),
            Some(other) => return Err(format!("`{key}` is not a string: {other}")),
        };
        if !id.is_empty() {
            return Ok(Some(id.to_string()));
        }
    }
    Ok(None)
}

pub(super) fn parse_account(obj: &Map<String, Value>) -> String {
    match obj.get("account") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(map)) => {
            if let Some(arr) = map.get("path").and_then(Value::as_array) {
                let segments: Vec<&str> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !segments.is_empty() {
                    return segments.join("/");
                }
            }
            if map.contains_key("unlabelled") {
                return "unlabelled".to_string();
            }
            for key in ["name", "id"] {
                if let Some(val) = map
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return val.to_string();
                }
            }
            "unlabelled".to_string()
        }
        _ => String::new(),
    }
}

/// The number of tokens in the field `name`, or `None` when it is absent or
/// `null`.
fn parse_count(fields: &Map<String, Value>, name: &str) -> Result<Option<u64>, String> {
    match fields.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{name}` is not a number of tokens: {value}")),
    }
}

/// The tokens of a row, or `None` when no field of it gives any: they are then
/// not known, which is not 0. The error says what is wrong, without the line.
pub(super) fn parse_token_counts(obj: &Map<String, Value>) -> Result<Option<TokenCounts>, String> {
    // The names of input, output, cache read and cache write.
    let (fields, names) = match obj.get("tokens") {
        None | Some(Value::Null) => (
            obj,
            [
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
            ],
        ),
        Some(Value::Object(fields)) => (fields, ["input", "output", "cache_read", "cache_write"]),
        Some(_) => {
            return Ok(parse_count(obj, "tokens")?.map(|input| TokenCounts {
                input,
                ..TokenCounts::default()
            }));
        }
    };
    let split = match fields.get("cache_write_split") {
        None | Some(Value::Null) => None,
        Some(Value::Object(split)) => parse_count(split, "one_hour")
            .map_err(|what| format!("{what}, in `cache_write_split`"))?,
        Some(other) => return Err(format!("`cache_write_split` is not an object: {other}")),
    };
    let [input, output, cache_read, cache_write] = [
        parse_count(fields, names[0])?,
        parse_count(fields, names[1])?,
        parse_count(fields, names[2])?,
        parse_count(fields, names[3])?,
    ];
    if [input, output, cache_read, cache_write, split]
        .iter()
        .all(Option::is_none)
    {
        return Ok(None);
    }
    let counts = TokenCounts {
        input: input.unwrap_or(0),
        output: output.unwrap_or(0),
        cache_read: cache_read.unwrap_or(0),
        cache_write: cache_write.unwrap_or(0),
        cache_write_1h: split.unwrap_or(0),
    };
    if counts.cache_write_1h > counts.cache_write {
        return Err(format!(
            "`cache_write_split.one_hour` {} is larger than `cache_write` {}",
            counts.cache_write_1h, counts.cache_write
        ));
    }
    Ok(Some(counts))
}

/// The cost written in a row, or `None` when none is; the module doc has the
/// order. The error says what is wrong, without the line.
pub(super) fn parse_written_cost(obj: &Map<String, Value>) -> Result<Option<u64>, String> {
    let written = |name: &str| obj.get(name).filter(|value| !value.is_null());
    if let Some(value) = written("cost_micros") {
        return value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`cost_micros` is not a whole number of 0 or more: {value}"));
    }
    for name in ["cost_usd", "reported_cost"] {
        if let Some(value) = written(name) {
            let usd = match value {
                Value::String(raw) => {
                    let trimmed = raw.trim();
                    let numeric = trimmed.strip_prefix('$').unwrap_or(trimmed).trim();
                    numeric.parse::<f64>().ok()
                }
                other => other.as_f64(),
            };
            return usd
                .and_then(usd_to_micros)
                .map(Some)
                .ok_or_else(|| format!("`{name}` is not an amount of 0 or more: {value}"));
        }
    }
    Ok(None)
}

/// The amounts of a row in micro-USD, by line: those of `costs`, as
/// `{"<line>": {"usd": "0.0125"}}` or `{"<line>": {"absent": "<why>"}}`. A row
/// of a ledger without `costs` has the written cost on the line `reported`, and
/// no other. The error says what is wrong, without the line.
pub(super) fn parse_cost_lines(obj: &Map<String, Value>) -> Result<BTreeMap<LineId, u64>, String> {
    let costs = match obj.get("costs") {
        None | Some(Value::Null) => {
            let reported = parse_written_cost(obj)?;
            return Ok(reported
                .map(|micros| (LineId("reported".to_string()), micros))
                .into_iter()
                .collect());
        }
        Some(Value::Object(costs)) => costs,
        Some(other) => return Err(format!("`costs` is not an object: {other}")),
    };
    let mut lines = BTreeMap::new();
    for (line, cost) in costs {
        let wrong =
            || format!("the line `{line}` of `costs` is not an amount of 0 or more: {cost}");
        let micros = match (cost.get("usd"), cost.get("absent")) {
            (Some(usd), None) => usd
                .as_str()
                .and_then(|usd| usd.parse().ok())
                .and_then(usd_to_micros)
                .ok_or_else(wrong)?,
            (None, Some(_)) => continue,
            _ => return Err(wrong()),
        };
        lines.insert(LineId(line.clone()), micros);
    }
    Ok(lines)
}

/// The cost of a row ([`row_cost_micros`]). An amount too large to count is an
/// error, not a row with no cost. The error says what is wrong, without the
/// line.
fn read_cost(
    obj: &Map<String, Value>,
    model: &str,
    tokens: Option<&TokenCounts>,
    prices: Option<&PriceTable>,
) -> Result<Option<u64>, String> {
    let price = prices.and_then(|table| table.lookup(model));
    let cost = row_cost_micros(parse_written_cost(obj)?, tokens, price);
    if cost.is_none() && tokens.is_some() && price.is_some() {
        return Err(format!(
            "the price of `{model}` gives no amount for the tokens"
        ));
    }
    Ok(cost)
}

pub(super) fn parse_timestamp(obj: &Map<String, Value>) -> Option<u64> {
    if let Some(ts) = obj
        .get("timestamp")
        .or_else(|| obj.get("ts"))
        .and_then(Value::as_u64)
    {
        return Some(ts);
    }
    if let Some(at) = obj.get("at").and_then(Value::as_str) {
        return parse_rfc3339_unix(at);
    }
    None
}

/// The ledger, counted from 1, and the line a call was read from.
type Place = (usize, usize);

impl TokenSource for JsonlTokenSource {
    fn read_rows(&self) -> Result<PricedRows, AppError> {
        let mut rows = Vec::new();
        let mut places: HashMap<String, Place> = HashMap::new();
        for (idx, path) in self.paths.iter().enumerate() {
            self.read_ledger(idx + 1, path, &mut places, &mut rows)?;
        }
        Ok(PricedRows {
            prices_version: self
                .prices
                .as_ref()
                .and_then(PriceTable::version)
                .map(ToString::to_string),
            rows,
        })
    }
}

/// Give every row of the ledger `path` to `row`, with the number of its line. The
/// header and the `end` line are not rows, and a ledger that has the first
/// without the second is an error: not every row arrived.
pub(super) fn each_row(
    path: &Path,
    mut row: impl FnMut(usize, &Map<String, Value>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let file = File::open(path).map_err(|err| {
        AppError::TokenSource(format!("failed to open {}: {err}", path.display()))
    })?;
    let reader = BufReader::new(file);
    let mut frame = Frame::Plain;

    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        let line = line_res.map_err(|err| {
            AppError::TokenSource(format!(
                "failed to read line {line_no} of {}: {err}",
                path.display()
            ))
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            AppError::TokenSource(format!(
                "invalid JSON on line {line_no} of {}: {err}",
                path.display()
            ))
        })?;
        let Some(obj) = value.as_object() else {
            return Err(AppError::TokenSource(format!(
                "expected JSON object on line {line_no} of {}",
                path.display()
            )));
        };

        // Lines after the end are of another output, which may be incomplete.
        if frame == Frame::Ended {
            return Err(AppError::TokenSource(format!(
                "line {line_no} of {} is after the `end` line",
                path.display()
            )));
        }
        // The header and the `end` line of `tokenprobe rows` are not calls.
        if let Some(header) = obj.get("tokenprobe_rows") {
            let found = match header.as_object() {
                Some(fields) => match fields.get("version") {
                    Some(version) if version.as_u64() == Some(1) => None,
                    Some(version) => Some(format!("`version` {version}")),
                    None => Some("no `version`".to_string()),
                },
                None => Some(header.to_string()),
            };
            if let Some(found) = found {
                return Err(AppError::TokenSource(format!(
                    "unsupported `tokenprobe_rows` header on line {line_no} of {}: \
                     expected `version` 1, found {found}",
                    path.display()
                )));
            }
            // The first of two joined outputs has no `end` line.
            if frame == Frame::Open {
                return Err(AppError::TokenSource(format!(
                    "second `tokenprobe_rows` header on line {line_no} of {}",
                    path.display()
                )));
            }
            frame = Frame::Open;
            continue;
        }
        // Without a header there is no `end` line, and a row can have the field.
        if frame == Frame::Open && obj.contains_key("end") {
            frame = Frame::Ended;
            continue;
        }
        row(line_no, obj)?;
    }
    if frame == Frame::Open {
        return Err(AppError::TokenSource(format!(
            "{} has a `tokenprobe_rows` header but no `end` line: not every row arrived",
            path.display()
        )));
    }
    Ok(())
}

/// Whether a row is a call. One that does not say what it is, is.
pub(super) fn is_call(obj: &Map<String, Value>) -> bool {
    obj.get("row")
        .and_then(Value::as_str)
        .is_none_or(|kind| kind == "call")
}

impl JsonlTokenSource {
    /// Append the calls of the ledger `path` to `rows`. `places` has where each
    /// call was read, over all the ledgers so far.
    fn read_ledger(
        &self,
        ledger_no: usize,
        path: &Path,
        places: &mut HashMap<String, Place>,
        rows: &mut Vec<UnattributedRow>,
    ) -> Result<(), AppError> {
        each_row(path, |line_no, obj| {
            if !is_call(obj) {
                return Ok(());
            }
            let timestamp = parse_timestamp(obj).ok_or_else(|| {
                AppError::TokenSource(format!(
                    "missing or invalid timestamp/`at` on line {line_no} of {}",
                    path.display()
                ))
            })?;
            let on_line = |what: String| {
                AppError::TokenSource(format!("{what} on line {line_no} of {}", path.display()))
            };
            let account = parse_account(obj);
            let model = obj
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let counts = parse_token_counts(obj).map_err(on_line)?;
            let tokens = counts.as_ref().map_or(0, TokenCounts::total);
            let cost_micros =
                read_cost(obj, &model, counts.as_ref(), self.prices.as_ref()).map_err(on_line)?;

            let tags = parse_tags(obj, line_no, path)?;
            let key = obj
                .get("explicit_work_unit")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .map(ToString::to_string);
            let marks = WorkMarks {
                key,
                ..work_marks(obj, &tags)
            };

            let call_id = match parse_call_id(obj).map_err(on_line)? {
                Some(call_id) => {
                    if let Some((first_ledger, first_line)) =
                        places.insert(call_id.clone(), (ledger_no, line_no))
                    {
                        return Err(AppError::TokenSource(format!(
                            "call `{call_id}` is in the ledgers twice: line {first_line} of \
                             ledger {first_ledger} and line {line_no} of ledger {ledger_no} ({})",
                            path.display()
                        )));
                    }
                    call_id
                }
                None => format!("row-{ledger_no}-{line_no}"),
            };

            rows.push(UnattributedRow {
                call_id,
                account,
                model,
                tokens,
                cost_micros,
                marks,
                timestamp,
            });
            Ok(())
        })
    }
}
