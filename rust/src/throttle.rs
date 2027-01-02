//! 登录失败计数与固定窗口限流（对应 api/throttle.py）。
//! 缓存键与 api/throttle.py 完全一致（sha1 摘要），两种实现共享同一份计数。

use crate::crypto::sha1_hex;
use crate::state::AppState;
use axum::http::HeaderMap;
use std::net::IpAddr;

fn key_of(scope: &str, ip: &str, username: &str) -> String {
    format!(
        "login:fail:{}",
        sha1_hex(format!("{}|{}|{}", scope, ip, username.trim().to_lowercase()).as_bytes())
    )
}

fn ip_key_of(scope: &str, ip: &str) -> String {
    format!(
        "login:fail:{}",
        sha1_hex(format!("{}-ip|{}", scope, ip).as_bytes())
    )
}

fn rate_key(scope: &str, ip: &str, bucket: i64, extra: &str) -> String {
    format!(
        "rate:{}",
        sha1_hex(format!("{}|{}|{}|{}", scope, ip, bucket, extra).as_bytes())
    )
}

/// 与 api/throttle.py 一致：按真实纪元秒整除窗口长度分桶（不是本地时间戳）。
fn rate_bucket(window: i64) -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp() / window.max(1)
}

pub(crate) fn cidr_match(cidr: &str, ip: &IpAddr) -> bool {
    let cidr = cidr.trim();
    if cidr.is_empty() {
        return false;
    }
    let (net, bits) = match cidr.split_once('/') {
        Some((n, b)) => (n, b.parse::<u32>().ok()),
        None => (cidr, None),
    };
    let Ok(net_ip) = net.parse::<IpAddr>() else {
        return false;
    };
    match (net_ip, ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let n = bits.unwrap_or(32).min(32);
            let mask = if n == 0 { 0 } else { u32::MAX << (32 - n) };
            (u32::from(a) & mask) == (u32::from(*b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let n = bits.unwrap_or(128).min(128);
            let mask = if n == 0 { 0 } else { u128::MAX << (128 - n) };
            (u128::from(a) & mask) == (u128::from(*b) & mask)
        }
        _ => false,
    }
}

/// api/throttle.py::_client_ip
pub fn client_ip(state: &AppState, headers: &HeaderMap, remote: Option<IpAddr>) -> String {
    let remote_text = remote.map(|ip| ip.to_string()).unwrap_or_default();
    let hops = match state.cfg.trusted_proxy_count {
        Some(n) if n > 0 => n,
        Some(_) => 0,
        None => {
            (if state.cfg.behind_proxy { 1 } else { 0 })
                + (if state.cfg.internal_proxy { 1 } else { 0 })
        }
    };
    if hops > 0 {
        if let Some(ip) = remote {
            let trusted = state
                .cfg
                .trusted_proxy_cidrs
                .iter()
                .any(|c| cidr_match(c, &ip));
            if trusted {
                let xff = headers
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let parts: Vec<&str> = xff
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                let idx = parts.len() as i64 - hops;
                if idx >= 0 && (idx as usize) < parts.len() {
                    // api/throttle.py::_valid_ip：非法 IP 不采信，回退到 remote。
                    if let Ok(parsed) = parts[idx as usize].parse::<IpAddr>() {
                        return parsed.to_string();
                    }
                    return remote_text;
                }
            }
        }
    }
    remote_text
}

pub fn blocked(state: &AppState, scope: &str, ip: &str, username: &str) -> bool {
    if state.cfg.login_max_attempts <= 0 {
        return false;
    }
    // api/throttle.py 的 _blocked：缓存异常时按“已锁定”处理（fail-closed）。
    match state.cache_get_int_checked(&key_of(scope, ip, username)) {
        Ok(v) => v >= state.cfg.login_max_attempts,
        Err(_) => true,
    }
}

pub fn ip_blocked(state: &AppState, scope: &str, ip: &str) -> bool {
    if state.cfg.login_ip_max_attempts <= 0 {
        return false;
    }
    match state.cache_get_int_checked(&ip_key_of(scope, ip)) {
        Ok(v) => v >= state.cfg.login_ip_max_attempts,
        Err(_) => true,
    }
}

pub fn fail(state: &AppState, scope: &str, ip: &str, username: &str) {
    state.cache_add_then_incr(&key_of(scope, ip, username), state.cfg.login_lock_seconds);
}

pub fn ip_fail(state: &AppState, scope: &str, ip: &str) {
    state.cache_add_then_incr(&ip_key_of(scope, ip), state.cfg.login_lock_seconds);
}

pub fn reset(state: &AppState, scope: &str, ip: &str, username: &str) {
    state.cache_delete(&key_of(scope, ip, username));
}

pub fn too_many(
    state: &AppState,
    scope: &str,
    ip: &str,
    limit: i64,
    window: i64,
    extra: &str,
) -> bool {
    if limit <= 0 {
        return false;
    }
    let bucket = rate_bucket(window);
    match state.cache_get_int_checked(&rate_key(scope, ip, bucket, extra)) {
        Ok(v) => v >= limit,
        Err(_) => true,
    }
}

pub fn hit(state: &AppState, scope: &str, ip: &str, window: i64, extra: &str) {
    let bucket = rate_bucket(window);
    state.cache_incr(&rate_key(scope, ip, bucket, extra), window);
}
