//! UTC date and time operations (`time.*`).
//!
//! Pure-Rust calendar arithmetic with zero external dependencies so `time.*`
//! works identically on Linux, macOS, Windows, and WebAssembly targets.

use serde_json::{Value as JsonValue, json};

const MS_PER_SECOND: i128 = 1_000;
const MS_PER_MINUTE: i128 = 60 * MS_PER_SECOND;
const MS_PER_HOUR: i128 = 60 * MS_PER_MINUTE;
const MS_PER_DAY: i128 = 24 * MS_PER_HOUR;
const MS_PER_WEEK: i128 = 7 * MS_PER_DAY;

const WEEKDAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_LONG: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UtcParts {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millisecond: u32,
    weekday_idx: usize,
}

/// Returns the current UTC timestamp as a structured object.
pub fn now(_args: &JsonValue) -> JsonValue {
    match current_epoch_ms() {
        Ok(ms) => timestamp_object(ms),
        Err(err) => json!({ "error": err }),
    }
}

/// Returns a Unix epoch value in the requested unit (`s`, `ms`, `us`, `ns`).
///
/// Uses an explicit `value`/`text` or piped `__input` timestamp if provided,
/// otherwise reads the current UTC clock.
pub fn unix(args: &JsonValue) -> JsonValue {
    let unit_raw = args.get("unit").and_then(|v| v.as_str()).unwrap_or("s");
    let (canonical_unit, factor_from_ms, divide_from_ms): (&str, i128, bool) = match unit_raw
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "s" | "sec" | "secs" | "second" | "seconds" => ("s", 1_000, true),
        "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => ("ms", 1, false),
        "us" | "micro" | "micros" | "microsecond" | "microseconds" => ("us", 1_000, false),
        "ns" | "nano" | "nanos" | "nanosecond" | "nanoseconds" => ("ns", 1_000_000, false),
        other => {
            return json!({
                "error": format!("unsupported time.unix unit '{other}' (expected s, ms, us, or ns)")
            });
        }
    };

    let epoch_ms = match resolve_optional_timestamp_ms(args, &["value", "text"]) {
        Ok(Some(ms)) => ms,
        Ok(None) => match current_epoch_ms() {
            Ok(ms) => ms,
            Err(err) => return json!({ "error": err }),
        },
        Err(err) => return json!({ "error": err }),
    };

    let value = if divide_from_ms {
        epoch_ms.div_euclid(factor_from_ms)
    } else {
        epoch_ms.saturating_mul(factor_from_ms)
    };

    let unix_s = epoch_ms.div_euclid(MS_PER_SECOND);
    let iso = format_iso_utc(epoch_ms);
    let value_json = i64::try_from(value)
        .map(|n| json!(n))
        .unwrap_or_else(|_| json!(value.to_string()));

    json!({
        "value": value_json,
        "unit": canonical_unit,
        "iso": iso,
        "unix_s": unix_s as i64,
        "unix_ms": epoch_ms as i64,
    })
}

/// Parses an ISO 8601 / RFC 3339 date/time string (or timestamp value) into a
/// canonical UTC timestamp object.
pub fn parse(args: &JsonValue) -> JsonValue {
    let raw = args
        .get("text")
        .or_else(|| args.get("value"))
        .or_else(|| args.get("__input"));

    let Some(raw) = raw else {
        return json!({ "error": "time.parse requires a 'text' argument or piped input" });
    };

    match parse_timestamp_value(raw) {
        Ok(ms) => timestamp_object(ms),
        Err(err) => json!({ "error": err }),
    }
}

/// Formats a UTC timestamp using Unicode tokens (`yyyy-MM-dd HH:mm:ss`) or
/// `strftime` tokens (`%Y-%m-%d %H:%M:%S`).
///
/// Uses an explicit `value`/`text` or piped `__input` timestamp if provided,
/// otherwise formats the current UTC clock.
pub fn format(args: &JsonValue) -> JsonValue {
    let pattern = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("yyyy-MM-dd'T'HH:mm:ss'Z'");

    let epoch_ms = match resolve_optional_timestamp_ms(args, &["value", "text"]) {
        Ok(Some(ms)) => ms,
        Ok(None) => match current_epoch_ms() {
            Ok(ms) => ms,
            Err(err) => return json!({ "error": err }),
        },
        Err(err) => return json!({ "error": err }),
    };

    let parts = parts_from_epoch_ms(epoch_ms);
    let rendered = render_format(pattern, parts);
    let iso = format_iso_utc(epoch_ms);

    json!({
        "text": rendered,
        "format": pattern,
        "iso": iso,
        "unix_s": epoch_ms.div_euclid(MS_PER_SECOND) as i64,
        "unix_ms": epoch_ms as i64,
    })
}

/// Adds a signed duration (`weeks`, `days`, `hours`, `minutes`, `seconds`,
/// `ms`/`milliseconds`) to a timestamp (piped `__input`, explicit `value`/`text`,
/// or current UTC clock if omitted).
pub fn add(args: &JsonValue) -> JsonValue {
    let base_ms = match resolve_optional_timestamp_ms(args, &["value", "text"]) {
        Ok(Some(ms)) => ms,
        Ok(None) => match current_epoch_ms() {
            Ok(ms) => ms,
            Err(err) => return json!({ "error": err }),
        },
        Err(err) => return json!({ "error": err }),
    };

    let mut delta_ms: i128 = 0;
    let fields: [(&str, i128); 7] = [
        ("weeks", MS_PER_WEEK),
        ("days", MS_PER_DAY),
        ("hours", MS_PER_HOUR),
        ("minutes", MS_PER_MINUTE),
        ("seconds", MS_PER_SECOND),
        ("ms", 1),
        ("milliseconds", 1),
    ];

    for (key, unit_ms) in fields {
        if let Some(val) = args.get(key)
            && !val.is_null()
        {
            match number_to_ms(val, unit_ms) {
                Ok(add_ms) => delta_ms = delta_ms.saturating_add(add_ms),
                Err(err) => return json!({ "error": format!("invalid time.add '{key}': {err}") }),
            }
        }
    }

    timestamp_object(base_ms.saturating_add(delta_ms))
}

/// Computes the signed difference between two timestamps in the requested unit
/// (`ms`, `seconds`, `minutes`, `hours`, `days`, `weeks`).
///
/// Resolution order:
/// - Both `from`/`start` and `to`/`end` -> `to - from`
/// - Piped `__input` + `to`/`end` -> `to - __input`
/// - Piped `__input` + `from`/`start` -> `__input - from`
/// - Only piped `__input` -> `now - __input` (elapsed time since input)
/// - Only `from`/`start` -> `now - from`
/// - Only `to`/`end` -> `to - now`
pub fn diff(args: &JsonValue) -> JsonValue {
    let unit_raw = args
        .get("unit")
        .and_then(|v| v.as_str())
        .unwrap_or("seconds");
    let (canonical_unit, divisor_ms): (&str, i128) = match unit_raw
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => ("ms", 1),
        "s" | "sec" | "secs" | "second" | "seconds" => ("seconds", MS_PER_SECOND),
        "m" | "min" | "mins" | "minute" | "minutes" => ("minutes", MS_PER_MINUTE),
        "h" | "hr" | "hrs" | "hour" | "hours" => ("hours", MS_PER_HOUR),
        "d" | "day" | "days" => ("days", MS_PER_DAY),
        "w" | "week" | "weeks" => ("weeks", MS_PER_WEEK),
        other => {
            return json!({
                "error": format!(
                    "unsupported time.diff unit '{other}' (expected ms, seconds, minutes, hours, days, or weeks)"
                )
            });
        }
    };

    let explicit_from = args
        .get("from")
        .or_else(|| args.get("start"))
        .filter(|v| !v.is_null());
    let explicit_to = args
        .get("to")
        .or_else(|| args.get("end"))
        .filter(|v| !v.is_null());
    let piped = args.get("__input").filter(|v| !v.is_null());

    let (from_ms, to_ms) = match (explicit_from, explicit_to, piped) {
        (Some(f), Some(t), _) => match (parse_timestamp_value(f), parse_timestamp_value(t)) {
            (Ok(f_ms), Ok(t_ms)) => (f_ms, t_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (None, Some(t), Some(p)) => match (parse_timestamp_value(p), parse_timestamp_value(t)) {
            (Ok(p_ms), Ok(t_ms)) => (p_ms, t_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (Some(f), None, Some(p)) => match (parse_timestamp_value(f), parse_timestamp_value(p)) {
            (Ok(f_ms), Ok(p_ms)) => (f_ms, p_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (None, None, Some(p)) => match (parse_timestamp_value(p), current_epoch_ms()) {
            (Ok(p_ms), Ok(now_ms)) => (p_ms, now_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (Some(f), None, None) => match (parse_timestamp_value(f), current_epoch_ms()) {
            (Ok(f_ms), Ok(now_ms)) => (f_ms, now_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (None, Some(t), None) => match (current_epoch_ms(), parse_timestamp_value(t)) {
            (Ok(now_ms), Ok(t_ms)) => (now_ms, t_ms),
            (Err(e), _) | (_, Err(e)) => return json!({ "error": e }),
        },
        (None, None, None) => {
            return json!({
                "error": "time.diff requires at least one timestamp (piped input, 'from', or 'to')"
            });
        }
    };

    let delta_ms = to_ms - from_ms;
    let value_json = if delta_ms % divisor_ms == 0 {
        json!((delta_ms / divisor_ms) as i64)
    } else {
        json!(delta_ms as f64 / divisor_ms as f64)
    };

    json!({
        "value": value_json,
        "unit": canonical_unit,
        "ms": delta_ms as i64,
        "seconds": delta_ms as f64 / MS_PER_SECOND as f64,
    })
}

/// Sleeps for the specified duration (`ms` and/or `seconds`, clamped to >= 0).
///
/// If `pass` is provided, returns `pass` after sleeping so pipelines can insert
/// backoff delays without clobbering state; otherwise returns `{ slept_ms }`.
pub fn sleep(args: &JsonValue) -> JsonValue {
    let mut total_ms: i128 = 0;
    if let Some(val) = args.get("ms").filter(|v| !v.is_null()) {
        match number_to_ms(val, 1) {
            Ok(ms) => total_ms = total_ms.saturating_add(ms),
            Err(err) => return json!({ "error": format!("invalid time.sleep 'ms': {err}") }),
        }
    }
    if let Some(val) = args.get("seconds").filter(|v| !v.is_null()) {
        match number_to_ms(val, MS_PER_SECOND) {
            Ok(ms) => total_ms = total_ms.saturating_add(ms),
            Err(err) => return json!({ "error": format!("invalid time.sleep 'seconds': {err}") }),
        }
    }

    let sleep_ms = total_ms.max(0) as u64;

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        if sleep_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        }
        if let Some(pass) = args.get("pass") {
            return pass.clone();
        }
        json!({ "slept_ms": sleep_ms })
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = sleep_ms;
        json!({ "error": "time.sleep is unavailable on wasm32-unknown-unknown" })
    }
}

fn current_epoch_ms() -> Result<i128, String> {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(dur) => Ok(dur.as_millis() as i128),
            Err(err) => Ok(-(err.duration().as_millis() as i128)),
        }
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        Err("system clock is unavailable on wasm32-unknown-unknown".to_string())
    }
}

fn resolve_optional_timestamp_ms(args: &JsonValue, keys: &[&str]) -> Result<Option<i128>, String> {
    for key in keys {
        if let Some(val) = args.get(*key)
            && !val.is_null()
        {
            return parse_timestamp_value(val).map(Some);
        }
    }
    if let Some(piped) = args.get("__input")
        && !piped.is_null()
    {
        // Ignore empty object state defaults when a workflow calls `time.now` /
        // `time.unix` / `time.format` without an explicit timestamp.
        if piped.as_object().is_some_and(|obj| {
            !obj.contains_key("unix_ms")
                && !obj.contains_key("unix_s")
                && !obj.contains_key("iso")
                && !obj.contains_key("text")
        }) {
            return Ok(None);
        }
        return parse_timestamp_value(piped).map(Some);
    }
    Ok(None)
}

fn parse_timestamp_value(value: &JsonValue) -> Result<i128, String> {
    match value {
        JsonValue::String(s) => parse_iso_datetime(s),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(interpret_epoch_number(i as i128))
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err("timestamp number must be finite".to_string());
                }
                if f.abs() >= 100_000_000_000.0 {
                    Ok(f.round() as i128)
                } else {
                    Ok((f * MS_PER_SECOND as f64).round() as i128)
                }
            } else {
                Err("invalid timestamp number".to_string())
            }
        }
        JsonValue::Object(obj) => {
            if let Some(ms) = obj.get("unix_ms").and_then(|v| v.as_i64()) {
                return Ok(ms as i128);
            }
            if let Some(s) = obj.get("unix_s").and_then(|v| v.as_i64()) {
                return Ok((s as i128) * MS_PER_SECOND);
            }
            if let Some(iso) = obj.get("iso").and_then(|v| v.as_str()) {
                return parse_iso_datetime(iso);
            }
            if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                return parse_iso_datetime(text);
            }
            Err("timestamp object must contain 'unix_ms', 'unix_s', 'iso', or 'text'".to_string())
        }
        _ => Err("timestamp must be an ISO string, unix number, or timestamp object".to_string()),
    }
}

fn interpret_epoch_number(n: i128) -> i128 {
    // Values >= 100_000_000_000 (~year 5138 in seconds, or 1973-03-03 in ms)
    // are interpreted as milliseconds; smaller values as seconds.
    if n.abs() >= 100_000_000_000 {
        n
    } else {
        n * MS_PER_SECOND
    }
}

fn number_to_ms(value: &JsonValue, unit_ms: i128) -> Result<i128, String> {
    if let Some(i) = value.as_i64() {
        Ok((i as i128).saturating_mul(unit_ms))
    } else if let Some(f) = value.as_f64() {
        if !f.is_finite() {
            return Err("duration must be a finite number".to_string());
        }
        Ok((f * unit_ms as f64).round() as i128)
    } else if let Some(s) = value.as_str() {
        let parsed = s
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("cannot parse '{s}' as a number"))?;
        if !parsed.is_finite() {
            return Err("duration must be a finite number".to_string());
        }
        Ok((parsed * unit_ms as f64).round() as i128)
    } else {
        Err("expected a numeric duration".to_string())
    }
}

fn parse_iso_datetime(input: &str) -> Result<i128, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty timestamp string".to_string());
    }

    // Pure numeric epoch string convenience (e.g. "1700000000" or "1700000000000").
    let is_numeric = trimmed.bytes().all(|b| b.is_ascii_digit())
        || (trimmed.starts_with('-')
            && trimmed.len() > 1
            && trimmed.as_bytes()[1..].iter().all(|b| b.is_ascii_digit()));
    if is_numeric && let Ok(n) = trimmed.parse::<i128>() {
        return Ok(interpret_epoch_number(n));
    }

    // Split date and optional time on 'T', 't', or ' '.
    let (date_part, time_and_tz) = match trimmed.find(['T', 't', ' ']) {
        Some(idx) => (&trimmed[..idx], Some(trimmed[idx + 1..].trim())),
        None => (trimmed, None),
    };

    let date_sep = if date_part.contains('-') {
        '-'
    } else if date_part.contains('/') {
        '/'
    } else {
        return Err(format!(
            "cannot parse date '{trimmed}' (expected YYYY-MM-DD or RFC 3339)"
        ));
    };

    let mut date_iter = date_part.split(date_sep);
    let year_s = date_iter
        .next()
        .ok_or_else(|| format!("invalid date '{trimmed}'"))?;
    let month_s = date_iter
        .next()
        .ok_or_else(|| format!("invalid date '{trimmed}'"))?;
    let day_s = date_iter
        .next()
        .ok_or_else(|| format!("invalid date '{trimmed}'"))?;
    if date_iter.next().is_some() {
        return Err(format!("invalid date '{trimmed}'"));
    }

    let year: i64 = year_s
        .parse()
        .map_err(|_| format!("invalid year in '{trimmed}'"))?;
    let month: u32 = month_s
        .parse()
        .map_err(|_| format!("invalid month in '{trimmed}'"))?;
    let day: u32 = day_s
        .parse()
        .map_err(|_| format!("invalid day in '{trimmed}'"))?;

    if !(1..=12).contains(&month) {
        return Err(format!("month out of range in '{trimmed}'"));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(format!("day out of range in '{trimmed}'"));
    }

    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut millisecond: u32 = 0;
    let mut tz_offset_ms: i128 = 0;

    if let Some(rest) = time_and_tz
        && !rest.is_empty()
    {
        let (time_part, tz_part) = split_time_and_tz(rest)?;
        let mut time_iter = time_part.split(':');
        let hour_s = time_iter
            .next()
            .ok_or_else(|| format!("invalid time in '{trimmed}'"))?;
        let min_s = time_iter
            .next()
            .ok_or_else(|| format!("invalid time in '{trimmed}'"))?;
        let sec_raw = time_iter.next();
        if time_iter.next().is_some() {
            return Err(format!("invalid time in '{trimmed}'"));
        }

        hour = hour_s
            .parse()
            .map_err(|_| format!("invalid hour in '{trimmed}'"))?;
        minute = min_s
            .parse()
            .map_err(|_| format!("invalid minute in '{trimmed}'"))?;

        if let Some(sec_part) = sec_raw {
            if let Some((s_str, frac_str)) = sec_part.split_once('.') {
                second = s_str
                    .parse()
                    .map_err(|_| format!("invalid second in '{trimmed}'"))?;
                millisecond = parse_fractional_ms(frac_str, trimmed)?;
            } else {
                second = sec_part
                    .parse()
                    .map_err(|_| format!("invalid second in '{trimmed}'"))?;
            }
        }

        if hour > 23 || minute > 59 || second > 59 {
            return Err(format!("time component out of range in '{trimmed}'"));
        }

        tz_offset_ms = parse_tz_offset_ms(tz_part, trimmed)?;
    }

    let days = days_from_civil(year, month, day) as i128;
    let local_ms = days * MS_PER_DAY
        + (hour as i128) * MS_PER_HOUR
        + (minute as i128) * MS_PER_MINUTE
        + (second as i128) * MS_PER_SECOND
        + (millisecond as i128);

    // Local time = UTC + offset  =>  UTC = local - offset.
    Ok(local_ms - tz_offset_ms)
}

fn split_time_and_tz(rest: &str) -> Result<(&str, Option<&str>), String> {
    if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
        return Ok((stripped, Some("Z")));
    }
    if let Some(idx) = rest.rfind(['+', '-']) {
        return Ok((&rest[..idx], Some(&rest[idx..])));
    }
    Ok((rest, None))
}

fn parse_fractional_ms(frac: &str, full: &str) -> Result<u32, String> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid fractional seconds in '{full}'"));
    }
    let bytes = frac.as_bytes();
    let d0 = (bytes[0] - b'0') as u32;
    let d1 = if bytes.len() > 1 {
        (bytes[1] - b'0') as u32
    } else {
        0
    };
    let d2 = if bytes.len() > 2 {
        (bytes[2] - b'0') as u32
    } else {
        0
    };
    Ok(d0 * 100 + d1 * 10 + d2)
}

fn parse_tz_offset_ms(tz: Option<&str>, full: &str) -> Result<i128, String> {
    let Some(tz) = tz else {
        return Ok(0);
    };
    if tz.eq_ignore_ascii_case("Z") {
        return Ok(0);
    }
    let sign: i128 = if tz.starts_with('+') {
        1
    } else if tz.starts_with('-') {
        -1
    } else {
        return Err(format!("invalid timezone offset '{tz}' in '{full}'"));
    };
    let digits = &tz[1..];
    let (h_str, m_str) = if let Some((h, m)) = digits.split_once(':') {
        (h, m)
    } else if digits.len() == 4 {
        (&digits[..2], &digits[2..])
    } else if digits.len() == 2 {
        (digits, "00")
    } else {
        return Err(format!("invalid timezone offset '{tz}' in '{full}'"));
    };
    let hours: u32 = h_str
        .parse()
        .map_err(|_| format!("invalid timezone hours in '{full}'"))?;
    let minutes: u32 = m_str
        .parse()
        .map_err(|_| format!("invalid timezone minutes in '{full}'"))?;
    if hours > 23 || minutes > 59 {
        return Err(format!("timezone offset out of range in '{full}'"));
    }
    Ok(sign * ((hours as i128) * MS_PER_HOUR + (minutes as i128) * MS_PER_MINUTE))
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

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (inverse of `days_from_civil`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn parts_from_epoch_ms(epoch_ms: i128) -> UtcParts {
    let days = epoch_ms.div_euclid(MS_PER_DAY) as i64;
    let rem_ms = epoch_ms.rem_euclid(MS_PER_DAY) as u64;
    let (year, month, day) = civil_from_days(days);

    let hour = (rem_ms / (MS_PER_HOUR as u64)) as u32;
    let rem_ms = rem_ms % (MS_PER_HOUR as u64);
    let minute = (rem_ms / (MS_PER_MINUTE as u64)) as u32;
    let rem_ms = rem_ms % (MS_PER_MINUTE as u64);
    let second = (rem_ms / (MS_PER_SECOND as u64)) as u32;
    let millisecond = (rem_ms % (MS_PER_SECOND as u64)) as u32;
    // 1970-01-01 was Thursday (index 4 in Sun=0..Sat=6).
    let weekday_idx = (days + 4).rem_euclid(7) as usize;

    UtcParts {
        year,
        month,
        day,
        hour,
        minute,
        second,
        millisecond,
        weekday_idx,
    }
}

fn format_iso_utc(epoch_ms: i128) -> String {
    let p = parts_from_epoch_ms(epoch_ms);
    if p.millisecond == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            p.year, p.month, p.day, p.hour, p.minute, p.second
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            p.year, p.month, p.day, p.hour, p.minute, p.second, p.millisecond
        )
    }
}

fn timestamp_object(epoch_ms: i128) -> JsonValue {
    let p = parts_from_epoch_ms(epoch_ms);
    let iso = format_iso_utc(epoch_ms);
    json!({
        "iso": iso,
        "unix_s": epoch_ms.div_euclid(MS_PER_SECOND) as i64,
        "unix_ms": epoch_ms as i64,
        "year": p.year,
        "month": p.month,
        "day": p.day,
        "hour": p.hour,
        "minute": p.minute,
        "second": p.second,
        "millisecond": p.millisecond,
        "weekday": WEEKDAYS_SHORT[p.weekday_idx],
    })
}

fn render_format(pattern: &str, p: UtcParts) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let bytes = pattern.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &pattern[i..];

        // Single-quoted literal escape (Unicode/date-fns style, e.g. 'T' or '' -> ').
        if bytes[i] == b'\'' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'\'' {
                out.push('\'');
                i += 1;
                continue;
            }
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = pattern[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        // strftime-style escapes (%Y, %m, %d, %H, %M, %S, %3f, %a, %A, %b, %B, %%).
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            if rest.starts_with("%3f") {
                out.push_str(&format!("{:03}", p.millisecond));
                i += 3;
                continue;
            }
            match bytes[i + 1] {
                b'Y' => {
                    out.push_str(&format!("{:04}", p.year));
                    i += 2;
                    continue;
                }
                b'y' => {
                    out.push_str(&format!("{:02}", p.year.rem_euclid(100)));
                    i += 2;
                    continue;
                }
                b'm' => {
                    out.push_str(&format!("{:02}", p.month));
                    i += 2;
                    continue;
                }
                b'd' => {
                    out.push_str(&format!("{:02}", p.day));
                    i += 2;
                    continue;
                }
                b'H' => {
                    out.push_str(&format!("{:02}", p.hour));
                    i += 2;
                    continue;
                }
                b'M' => {
                    out.push_str(&format!("{:02}", p.minute));
                    i += 2;
                    continue;
                }
                b'S' => {
                    out.push_str(&format!("{:02}", p.second));
                    i += 2;
                    continue;
                }
                b'a' => {
                    out.push_str(WEEKDAYS_SHORT[p.weekday_idx]);
                    i += 2;
                    continue;
                }
                b'A' => {
                    out.push_str(WEEKDAYS_LONG[p.weekday_idx]);
                    i += 2;
                    continue;
                }
                b'b' => {
                    out.push_str(MONTHS_SHORT[(p.month - 1) as usize]);
                    i += 2;
                    continue;
                }
                b'B' => {
                    out.push_str(MONTHS_LONG[(p.month - 1) as usize]);
                    i += 2;
                    continue;
                }
                b'%' => {
                    out.push('%');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        // Unicode / LDML-style tokens (longest match first).
        let matched = if rest.starts_with("yyyy") || rest.starts_with("YYYY") {
            out.push_str(&format!("{:04}", p.year));
            4
        } else if rest.starts_with("yy") || rest.starts_with("YY") {
            out.push_str(&format!("{:02}", p.year.rem_euclid(100)));
            2
        } else if rest.starts_with("MMMM") {
            out.push_str(MONTHS_LONG[(p.month - 1) as usize]);
            4
        } else if rest.starts_with("MMM") {
            out.push_str(MONTHS_SHORT[(p.month - 1) as usize]);
            3
        } else if rest.starts_with("MM") {
            out.push_str(&format!("{:02}", p.month));
            2
        } else if rest.starts_with("EEEE") {
            out.push_str(WEEKDAYS_LONG[p.weekday_idx]);
            4
        } else if rest.starts_with("EEE") {
            out.push_str(WEEKDAYS_SHORT[p.weekday_idx]);
            3
        } else if rest.starts_with("dd") || rest.starts_with("DD") {
            out.push_str(&format!("{:02}", p.day));
            2
        } else if rest.starts_with("HH") {
            out.push_str(&format!("{:02}", p.hour));
            2
        } else if rest.starts_with("mm") {
            out.push_str(&format!("{:02}", p.minute));
            2
        } else if rest.starts_with("SSS") {
            out.push_str(&format!("{:03}", p.millisecond));
            3
        } else if rest.starts_with("ss") {
            out.push_str(&format!("{:02}", p.second));
            2
        } else {
            0
        };

        if matched > 0 {
            i += matched;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_and_unix_return_consistent_utc_timestamps() {
        let current = now(&json!({}));
        assert!(current.get("error").is_none());
        let iso = current["iso"].as_str().expect("iso string");
        assert!(iso.ends_with('Z'));
        assert!(current["unix_s"].as_i64().unwrap() > 1_700_000_000);
        assert!(current["unix_ms"].as_i64().unwrap() >= current["unix_s"].as_i64().unwrap() * 1000);

        let unix_ms = unix(&json!({ "unit": "ms", "__input": current }));
        assert_eq!(unix_ms["unit"], json!("ms"));
        assert_eq!(unix_ms["value"], current["unix_ms"]);

        let unix_s = unix(&json!({ "unit": "s", "value": "2026-12-21T00:00:00Z" }));
        assert_eq!(unix_s["unit"], json!("s"));
        assert_eq!(unix_s["iso"], json!("2026-12-21T00:00:00Z"));
    }

    #[test]
    fn parse_handles_iso_date_datetime_fractions_and_offsets() {
        let date_only = parse(&json!({ "text": "2026-12-21" }));
        assert_eq!(date_only["iso"], json!("2026-12-21T00:00:00Z"));
        assert_eq!(date_only["year"], json!(2026));
        assert_eq!(date_only["month"], json!(12));
        assert_eq!(date_only["day"], json!(21));
        assert_eq!(date_only["weekday"], json!("Mon"));

        let with_offset = parse(&json!({ "text": "2026-12-21T09:18:43.25-08:00" }));
        assert_eq!(with_offset["iso"], json!("2026-12-21T17:18:43.250Z"));
        assert_eq!(with_offset["hour"], json!(17));
        assert_eq!(with_offset["minute"], json!(18));
        assert_eq!(with_offset["second"], json!(43));
        assert_eq!(with_offset["millisecond"], json!(250));

        // Leap year validation.
        let leap_ok = parse(&json!({ "text": "2024-02-29" }));
        assert_eq!(leap_ok["iso"], json!("2024-02-29T00:00:00Z"));
        let leap_err = parse(&json!({ "text": "2025-02-29" }));
        assert!(leap_err["error"].as_str().is_some());
    }

    #[test]
    fn add_format_and_diff_compose_in_pipelines() {
        let base = parse(&json!({ "text": "2026-12-21T12:30:45Z" }));
        let plus_week = add(&json!({ "__input": base, "days": 7 }));
        assert_eq!(plus_week["iso"], json!("2026-12-28T12:30:45Z"));

        let formatted = format(&json!({ "__input": plus_week, "format": "yyyy-MM-dd" }));
        assert_eq!(formatted["text"], json!("2026-12-28"));

        let formatted_long = format(&json!({
            "__input": plus_week,
            "format": "EEE, MMM dd yyyy HH:mm:ss 'UTC'"
        }));
        assert_eq!(
            formatted_long["text"],
            json!("Mon, Dec 28 2026 12:30:45 UTC")
        );

        let formatted_strftime = format(&json!({
            "__input": plus_week,
            "format": "%Y/%m/%d %H:%M"
        }));
        assert_eq!(formatted_strftime["text"], json!("2026/12/28 12:30"));

        let diff_s = diff(&json!({
            "__input": base,
            "to": plus_week,
            "unit": "seconds"
        }));
        assert_eq!(diff_s["value"], json!(7 * 86_400));
        assert_eq!(diff_s["unit"], json!("seconds"));

        let diff_days = diff(&json!({
            "from": base,
            "to": plus_week,
            "unit": "days"
        }));
        assert_eq!(diff_days["value"], json!(7));

        let minus_two_hours = add(&json!({ "__input": base, "hours": -2, "minutes": 15 }));
        assert_eq!(minus_two_hours["iso"], json!("2026-12-21T10:45:45Z"));
    }

    #[test]
    fn pre_epoch_dates_round_trip() {
        let pre = parse(&json!({ "text": "1969-12-31T23:59:59Z" }));
        assert_eq!(pre["iso"], json!("1969-12-31T23:59:59Z"));
        assert_eq!(pre["unix_s"], json!(-1));
        assert_eq!(pre["weekday"], json!("Wed"));
    }

    #[test]
    fn sleep_returns_slept_ms_and_supports_pass() {
        let out = sleep(&json!({ "ms": 1 }));
        assert_eq!(out["slept_ms"], json!(1));

        let passed = sleep(&json!({ "ms": 0, "pass": { "step": "ok" } }));
        assert_eq!(passed, json!({ "step": "ok" }));
    }
}
