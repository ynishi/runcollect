//! JSONL adapter implementing [`runcollect_core::app::TokenSource`].

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use runcollect_core::app::{AppError, TokenSource};
use runcollect_core::domain::{CommitHash, RepoName, UnattributedRow, WorkMarks};
use serde::Deserialize;
use serde_json::{Map, Value};

/// Per-1M-token USD pricing rates for a single model.
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
pub struct ModelPrice {
    /// USD per 1M input tokens.
    #[serde(default)]
    pub input: f64,
    /// USD per 1M output tokens.
    #[serde(default)]
    pub output: f64,
    /// USD per 1M cache-read tokens.
    #[serde(default)]
    pub cache_read: f64,
    /// USD per 1M cache-write tokens.
    #[serde(default)]
    pub cache_write: f64,
}

impl ModelPrice {
    /// Estimate integer micro-USD cost from token breakdown counts.
    ///
    /// Because rates are expressed in USD per 1M tokens, `tokens * rate`
    /// directly yields micro-USD (`1 USD = 1_000_000 micros`).
    pub fn estimate_cost_micros(
        &self,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> u64 {
        let total = (input as f64) * self.input
            + (output as f64) * self.output
            + (cache_read as f64) * self.cache_read
            + (cache_write as f64) * self.cache_write;
        if total.is_finite() && total >= 0.0 {
            total.round() as u64
        } else {
            0
        }
    }
}

/// Lookup table mapping model identifiers to per-1M-token USD prices.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PriceTable {
    models: HashMap<String, ModelPrice>,
}

impl PriceTable {
    /// Create a [`PriceTable`] from an explicit map of model identifiers to rates.
    pub fn new(models: HashMap<String, ModelPrice>) -> Self {
        Self { models }
    }

    /// Parse a JSON price table accepting either
    /// `{"models": {"<model>": {...}}}` or a top-level `{"<model>": {...}}` map.
    pub fn from_json_str(json: &str) -> Result<Self, AppError> {
        let value: Value = serde_json::from_str(json)
            .map_err(|err| AppError::TokenSource(format!("invalid price table JSON: {err}")))?;
        let Some(obj) = value.as_object() else {
            return Err(AppError::TokenSource(
                "price table JSON must be an object".to_string(),
            ));
        };
        if let Some(models_val) = obj.get("models")
            && models_val.is_object()
            && let Ok(models) =
                serde_json::from_value::<HashMap<String, ModelPrice>>(models_val.clone())
        {
            return Ok(Self { models });
        }
        let models =
            serde_json::from_value::<HashMap<String, ModelPrice>>(value).map_err(|err| {
                AppError::TokenSource(format!("invalid model entries in price table: {err}"))
            })?;
        Ok(Self { models })
    }

    /// Load a [`PriceTable`] from a JSON file on disk.
    pub fn from_file(path: &Path) -> Result<Self, AppError> {
        let raw = fs::read_to_string(path).map_err(|err| {
            AppError::TokenSource(format!(
                "failed to read price table {}: {err}",
                path.display()
            ))
        })?;
        Self::from_json_str(&raw)
    }

    /// Look up pricing for `model`, trying exact match first and falling back
    /// to the longest matching prefix key for versioned model identifiers.
    pub fn lookup(&self, model: &str) -> Option<&ModelPrice> {
        if let Some(price) = self.models.get(model) {
            return Some(price);
        }
        self.models
            .iter()
            .filter(|(key, _)| !key.is_empty() && model.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .map(|(_, price)| price)
    }

    /// Estimate micro-USD cost for `model` and token breakdown, returning `None`
    /// when `model` is not found in the table.
    pub fn estimate_cost_micros(
        &self,
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> Option<u64> {
        self.lookup(model)
            .map(|price| price.estimate_cost_micros(input, output, cache_read, cache_write))
    }
}

/// Reads `tokenprobe`-style JSONL ledger entries into linear [`UnattributedRow`]s.
///
/// Supports both the native `tokenprobe rows` JSONL schema (including header
/// lines, `"row": "call"` filtering, structured `account` / `tokens` objects,
/// `reported_cost` strings, and RFC 3339 `at` timestamps) and the simplified
/// flat JSONL schema.
///
/// A `tokenprobe_rows` header must say `version` 1 and be the only one in the
/// file. A file with a header must also stop at its `end` line, without which
/// not every row arrived. A file with no header is read as it is.
///
/// An element of `tags` is a string, or an object with a string `tag`. The tags
/// `#commit:<hash>`, `#repo:<owner/name>`, `#issue:<n>` and `#pr:<n>`, and the
/// field `explicit_work_unit` (the key of a work unit), mark the work a row was
/// for. The key is tried first, then the commits, then `#issue` and `#pr`,
/// which count only when the row names exactly one repository. A row that no
/// mark places is placed by time, only among the work of the repositories its
/// `#repo` tags name, if it has any.
/// [`attribute_row_with_lookback`](runcollect_core::domain::attribute_row_with_lookback)
/// states the full order.
#[derive(Debug, Clone)]
pub struct JsonlTokenSource {
    path: Option<PathBuf>,
    prices: Option<PriceTable>,
}

impl JsonlTokenSource {
    /// Create a token source reading from `path`, or returning no rows when `None`.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path, prices: None }
    }

    /// Configure an optional [`PriceTable`] used as a fallback to estimate
    /// micro-USD cost when a ledger row reports no cost (`0`).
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
fn parse_tags(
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
fn tag_value<'a>(tag: &'a str, prefix: &str) -> Option<&'a str> {
    tag.trim()
        .strip_prefix(prefix)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// What the tags say about the work a row was for. Tags are the user's own
/// words: another tag, or a value that is not a hash or a number, is no mark.
fn work_marks(tags: &[String]) -> WorkMarks {
    let mut marks = WorkMarks::default();
    for tag in tags {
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

fn parse_call_id(obj: &Map<String, Value>, line_no: usize) -> String {
    for key in ["call_id", "call", "id"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return id.to_string();
        }
    }
    format!("row-{line_no}")
}

fn parse_account(obj: &Map<String, Value>) -> String {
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

struct TokenBreakdown {
    total: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

fn parse_token_breakdown(obj: &Map<String, Value>) -> TokenBreakdown {
    match obj.get("tokens") {
        Some(Value::Number(n)) => {
            let total = n.as_u64().unwrap_or(0);
            TokenBreakdown {
                total,
                input: total,
                output: 0,
                cache_read: 0,
                cache_write: 0,
            }
        }
        Some(Value::Object(map)) => {
            let input = map.get("input").and_then(Value::as_u64).unwrap_or(0);
            let output = map.get("output").and_then(Value::as_u64).unwrap_or(0);
            let cache_read = map.get("cache_read").and_then(Value::as_u64).unwrap_or(0);
            let cache_write = map.get("cache_write").and_then(Value::as_u64).unwrap_or(0);
            let total = input
                .saturating_add(output)
                .saturating_add(cache_read)
                .saturating_add(cache_write);
            TokenBreakdown {
                total,
                input,
                output,
                cache_read,
                cache_write,
            }
        }
        _ => {
            let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let output = obj
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = obj
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_write = obj
                .get("cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total = input
                .saturating_add(output)
                .saturating_add(cache_read)
                .saturating_add(cache_write);
            TokenBreakdown {
                total,
                input,
                output,
                cache_read,
                cache_write,
            }
        }
    }
}

fn usd_to_micros(usd: f64) -> u64 {
    if usd.is_finite() && usd >= 0.0 {
        (usd * 1_000_000.0).round() as u64
    } else {
        0
    }
}

fn parse_cost_micros(obj: &Map<String, Value>) -> u64 {
    if let Some(micros) = obj.get("cost_micros").and_then(Value::as_u64) {
        return micros;
    }
    if let Some(usd) = obj.get("cost_usd").and_then(Value::as_f64) {
        return usd_to_micros(usd);
    }
    match obj.get("reported_cost") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            let numeric = trimmed.strip_prefix('$').unwrap_or(trimmed).trim();
            numeric.parse::<f64>().map(usd_to_micros).unwrap_or(0)
        }
        Some(Value::Number(n)) => n.as_f64().map(usd_to_micros).unwrap_or(0),
        _ => 0,
    }
}

fn parse_timestamp(obj: &Map<String, Value>) -> Option<u64> {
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

impl TokenSource for JsonlTokenSource {
    fn read_rows(&self) -> Result<Vec<UnattributedRow>, AppError> {
        let Some(ref path) = self.path else {
            return Ok(Vec::new());
        };
        let file = File::open(path).map_err(|err| {
            AppError::TokenSource(format!("failed to open {}: {err}", path.display()))
        })?;
        let reader = BufReader::new(file);
        let mut rows = Vec::new();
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
            if obj.contains_key("end") {
                if frame == Frame::Open {
                    frame = Frame::Ended;
                }
                continue;
            }
            // When `"row"` is present, ingest only `"call"` rows (skip `"tool_call"` etc.).
            if let Some(row_kind) = obj.get("row").and_then(Value::as_str)
                && row_kind != "call"
            {
                continue;
            }

            let timestamp = parse_timestamp(obj).ok_or_else(|| {
                AppError::TokenSource(format!(
                    "missing or invalid timestamp/`at` on line {line_no} of {}",
                    path.display()
                ))
            })?;
            let call_id = parse_call_id(obj, line_no);
            let account = parse_account(obj);
            let model = obj
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let breakdown = parse_token_breakdown(obj);
            let tokens = breakdown.total;
            let mut cost_micros = parse_cost_micros(obj);
            if cost_micros == 0
                && let Some(ref prices) = self.prices
                && let Some(estimated) = prices.estimate_cost_micros(
                    &model,
                    breakdown.input,
                    breakdown.output,
                    breakdown.cache_read,
                    breakdown.cache_write,
                )
            {
                cost_micros = estimated;
            }

            let tags = parse_tags(obj, line_no, path)?;
            let key = obj
                .get("explicit_work_unit")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .map(ToString::to_string);
            let marks = WorkMarks {
                key,
                ..work_marks(&tags)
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
        }

        if frame == Frame::Open {
            return Err(AppError::TokenSource(format!(
                "{} has a `tokenprobe_rows` header but no `end` line: not every row arrived",
                path.display()
            )));
        }
        Ok(rows)
    }
}
