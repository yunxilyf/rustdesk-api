//! 时间与响应小工具。

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, PrimitiveDateTime, UtcOffset};

/// 项目 USE_TZ=False，TIME_ZONE=Asia/Shanghai：库中与响应里都是朴素本地时间。
pub type LocalDateTime = PrimitiveDateTime;

fn local_offset() -> UtcOffset {
    UtcOffset::from_hms(8, 0, 0).unwrap_or(UtcOffset::UTC)
}

pub fn now() -> LocalDateTime {
    let dt = OffsetDateTime::now_utc().to_offset(local_offset());
    PrimitiveDateTime::new(dt.date(), dt.time())
}

fn fmt_seconds(dt: &LocalDateTime, sep: &str) -> String {
    let fmt = if sep == "T" {
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]")
    } else {
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]")
    };
    let base = dt.format(fmt).unwrap_or_default();
    if dt.microsecond() == 0 {
        base
    } else {
        format!("{}.{:06}", base, dt.microsecond())
    }
}

/// 原 Python 版 sqlite 后端的 datetime 文本：有微秒时带 6 位小数。
pub fn fmt_dt(dt: &LocalDateTime) -> String {
    fmt_seconds(dt, " ")
}

/// 不带小数秒的本地时间文本（对应 Django 的 "%Y-%m-%d %H:%M:%S"）。
pub fn fmt_dt_seconds(dt: &LocalDateTime) -> String {
    dt.format(time::macros::format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ))
    .unwrap_or_default()
}

/// 带 T 分隔的 ISO 文本：有微秒时带 6 位小数。
pub fn fmt_dt_iso(dt: &LocalDateTime) -> String {
    fmt_seconds(dt, "T")
}

pub fn parse_dt(text: &str) -> Option<LocalDateTime> {
    let s = text.trim();
    if let Ok(dt) = PrimitiveDateTime::parse(
        s,
        time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:1+]"
        ),
    ) {
        return Some(dt);
    }
    if let Ok(dt) = PrimitiveDateTime::parse(
        s,
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    ) {
        return Some(dt);
    }
    if let Ok(dt) = PrimitiveDateTime::parse(
        s,
        time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:1+]"
        ),
    ) {
        return Some(dt);
    }
    if let Ok(dt) = PrimitiveDateTime::parse(
        s,
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
    ) {
        return Some(dt);
    }
    // 带时区偏移的 ISO 时间（如 2026-01-01T00:00:00+08:00）
    if let Ok(dt) = OffsetDateTime::parse(s, &Rfc3339) {
        let local = dt.to_offset(local_offset());
        return Some(PrimitiveDateTime::new(local.date(), local.time()));
    }
    None
}

pub fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    (status, [(header::CONTENT_TYPE, "application/json")], text).into_response()
}

pub fn json_ok(body: serde_json::Value) -> Response {
    json_response(StatusCode::OK, body)
}

pub fn text_response(status: StatusCode, body: &str) -> Response {
    // Python 侧全是 HttpResponse(..., content_type="text/plain")：不带 charset。
    (
        status,
        [(header::CONTENT_TYPE, "text/plain")],
        body.to_string(),
    )
        .into_response()
}

pub fn empty_response(status: StatusCode) -> Response {
    status.into_response()
}

/// 把同步的数据库 / 文件处理放到 tokio 的阻塞线程池上执行。
///
/// 处理器里的 rusqlite 调用都是阻塞的：直接写在 async fn 里会占住异步工作线程，
/// 几个慢查询就能让所有请求（包括 /api/health）排队。spawn_blocking 让等待发生在
/// 专门的阻塞线程池，异步线程可以继续接受连接。
pub async fn blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(resp) => resp,
        Err(_) => empty_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// 原 Python 版 的 str(value) 截断：按 Unicode 字符数截断。
pub fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Python 的 round(x, 2) 银行家舍入（近似）：用 format 的 ties-away 差异可忽略，
/// 这里按 Python 行为处理恰好 .xx5 的偶数舍入。
pub fn round_half_even(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    let scaled = value * factor;
    let floor = scaled.floor();
    let diff = scaled - floor;
    let rounded = if (diff - 0.5).abs() < 1e-9 {
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / factor
}

/// Python 的 format(x, 'g') 近似：用于 convert_filesize 的数字部分。
pub fn py_round_str(value: f64, digits: usize) -> String {
    let r = round_half_even(value, digits as i32);
    // Python round 后 str() 不带多余的 0：1.50 -> 1.5，1.0 -> 1.0
    let s = format!("{:.*}", digits, r);
    if !s.contains('.') {
        return s;
    }
    let trimmed = s.trim_end_matches('0');
    let trimmed = if trimmed.ends_with('.') {
        format!("{}0", trimmed)
    } else {
        trimmed.to_string()
    };
    trimmed
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_reference_sqlite() {
        let dt = parse_dt("2026-01-02 03:04:05").unwrap();
        assert_eq!(fmt_dt(&dt), "2026-01-02 03:04:05");
        let dt = parse_dt("2026-01-02 03:04:05.123456").unwrap();
        assert_eq!(fmt_dt(&dt), "2026-01-02 03:04:05.123456");
    }

    #[test]
    fn parses_iso_and_offset_times() {
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-02T03:04:05.999Z").unwrap()),
            "2026-01-02 11:04:05.999000"
        );
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-02T03:04:05+08:00").unwrap()),
            "2026-01-02 03:04:05"
        );
        assert!(parse_dt("not-a-time").is_none());
        assert!(parse_dt("").is_none());
    }

    #[test]
    fn parses_fraction_digits_and_offsets_like_chrono() {
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-02 03:04:05.5").unwrap()),
            "2026-01-02 03:04:05.500000"
        );
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-02T03:04:05.123456789").unwrap()),
            "2026-01-02 03:04:05.123456"
        );
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-02T03:04:05+08:00").unwrap()),
            "2026-01-02 03:04:05"
        );
        // 负偏移跨日：-08:00 的 1 月 1 日 20:00 是 UTC 1 月 2 日 04:00，本地（+08:00）12:00。
        assert_eq!(
            fmt_dt(&parse_dt("2026-01-01T20:00:00-08:00").unwrap()),
            "2026-01-02 12:00:00"
        );
        assert!(parse_dt("2026-13-01 00:00:00").is_none());
        assert!(parse_dt("2026-01-02 03:04").is_none());
    }

    #[test]
    fn iso_formatter_keeps_seconds_and_micros() {
        let dt = parse_dt("2026-01-02 03:04:05").unwrap();
        assert_eq!(fmt_dt_iso(&dt), "2026-01-02T03:04:05");
        assert_eq!(fmt_dt_seconds(&dt), "2026-01-02 03:04:05");
        let dt = parse_dt("2026-01-02 03:04:05.120000").unwrap();
        assert_eq!(fmt_dt_iso(&dt), "2026-01-02T03:04:05.120000");
    }

    #[test]
    fn truncates_by_chars() {
        assert_eq!(truncate_chars("地址簿名称", 3), "地址簿");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }
}
