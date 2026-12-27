//! JSONL adapter implementing [`runcollect_core::app::TokenSource`].

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use runcollect_core::app::{AppError, TokenSource};
use runcollect_core::domain::UnattributedRow;
use serde_json::{Map, Value};

/// Reads `tokenprobe`-style JSONL ledger entries into linear [`UnattributedRow`]s.
///
/// Supports both the native `tokenprobe rows` JSONL schema (including header
/// lines, `"row": "call"` filtering, structured `account` / `tokens` objects,
/// `reported_cost` strings, and RFC 3339 `at` timestamps) and the simplified
/// flat JSONL schema.
#[derive(Debug, Clone)]
pub struct JsonlTokenSource {
    path: Option<PathBuf>,
    repo_prefix: Option<String>,
}

impl JsonlTokenSource {
    /// Create a token source reading from `path`, or returning no rows when `None`.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            repo_prefix: None,
        }
    }

    /// Configure the repository slug used to normalize `#issue:<N>` and `#pr:<N>`
    /// tags into `<repo>#<N>` work-unit keys.
    pub fn with_repo(mut self, repo: impl Into<String>) -> Self {
        let repo = repo.into();
        if !repo.trim().is_empty() {
            self.repo_prefix = Some(repo);
        }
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

fn extract_work_unit_from_tags(tags: &[String], repo_prefix: Option<&str>) -> Option<String> {
    for raw in tags {
        let tag = raw.trim();
        if let Some(num) = tag
            .strip_prefix("#issue:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(match repo_prefix {
                Some(repo) => format!("{repo}#{num}"),
                None => format!("issue#{num}"),
            });
        }
        if let Some(num) = tag
            .strip_prefix("#pr:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(match repo_prefix {
                Some(repo) => format!("{repo}#{num}"),
                None => format!("pr#{num}"),
            });
        }
        if let Some(sha) = tag
            .strip_prefix("#commit:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(sha.to_string());
        }
    }
    None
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

fn parse_tokens(obj: &Map<String, Value>) -> u64 {
    match obj.get("tokens") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Object(map)) => {
            let mut total: u64 = 0;
            for key in ["input", "output", "cache_read", "cache_write"] {
                if let Some(n) = map.get(key).and_then(Value::as_u64) {
                    total = total.saturating_add(n);
                }
            }
            total
        }
        _ => obj
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(
                obj.get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ),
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

            // Skip `tokenprobe rows` header and footer lines.
            if obj.contains_key("tokenprobe_rows") || obj.contains_key("end") {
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
            let tokens = parse_tokens(obj);
            let cost_micros = parse_cost_micros(obj);

            let tags: Vec<String> = obj
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let explicit_work_unit = obj
                .get("explicit_work_unit")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .map(ToString::to_string)
                .or_else(|| extract_work_unit_from_tags(&tags, self.repo_prefix.as_deref()));

            rows.push(UnattributedRow {
                call_id,
                account,
                model,
                tokens,
                cost_micros,
                explicit_work_unit,
                timestamp,
            });
        }

        Ok(rows)
    }
}
