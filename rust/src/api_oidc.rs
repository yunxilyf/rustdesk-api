//! OIDC / OAuth 客户端登录端点（对应 api/views_pro.py 的 oidc_auth_query / console_oauth_start /
//! oidc_auth / oidc_callback，以及 api/oidc.py、api/oauth.py 的核心逻辑）。
//!
//! 安全要点：issuer / discovery 返回的端点 / 重定向目标全部走同一套 SSRF 校验——
//! 只允许 HTTPS（DEBUG 模式额外允许本机 HTTP），解析域名后取首个公网 IP，
//! 再用 reqwest 的 resolve 把 TCP 固定到该 IP，TLS SNI 与证书校验仍使用原主机名；
//! 重定向不交给 reqwest 自动跟随，而是逐跳重新校验。

use crate::auth;
use crate::crypto;
use crate::models::{get_user, User};
use crate::req::into_ctx;
use crate::state::AppState;
use crate::throttle;
use crate::util::{self, fmt_dt, now, parse_dt, truncate_chars, LocalDateTime};
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use rand::RngCore;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const DISCOVERY_CACHE_SECONDS: i64 = 3600;
const LOGIN_TTL_SECONDS: i64 = 300;
const COMPLETED_LOGIN_TTL_SECONDS: i64 = 60;
const HTTP_TIMEOUT_SECONDS: u64 = 8;
const HTTP_MAX_BYTES: usize = 1024 * 1024;
const JWT_LEEWAY_SECONDS: i64 = 60;
/// 客户端轮询时靠这个子串判断“还没完成”，文案不能改。
const PENDING_ERROR: &str = "No authed oidc is found";

const GITHUB_AUTHORIZE_URL: &str = "https://github.com/login/oauth/authorize";
const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER_URL: &str = "https://api.github.com/user";
const GITHUB_EMAILS_URL: &str = "https://api.github.com/user/emails";
const GOOGLE_ISSUER: &str = "https://accounts.google.com";
const SUPPORTED_TYPES: [&str; 3] = ["github", "google", "oidc"];
const CONSOLE_STATE_COOKIE: &str = "oidc_console_state";
const CONSOLE_NEXT_COOKIE: &str = "oidc_console_next";

// ---------------------------------------------------------------------------
// 错误类型
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct OidcError(String);

impl std::fmt::Display for OidcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 回调页需要区分“可展示的业务错误”和“内部错误（只回通用文案）”。
enum FlowError {
    Oidc(String),
    Internal(String),
}

impl From<OidcError> for FlowError {
    fn from(e: OidcError) -> Self {
        FlowError::Oidc(e.0)
    }
}

fn db_err(e: rusqlite::Error) -> FlowError {
    FlowError::Internal(e.to_string())
}

// ---------------------------------------------------------------------------
// 配置与 provider
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct OidcCfg {
    issuer: String,
    client_id: String,
    client_secret: String,
    scopes: String,
    label: String,
}

#[derive(Clone)]
struct Provider {
    legacy: bool,
    op: String,
    name: String,
    oauth_type: String,
    client_id: String,
    client_secret: String,
    issuer: String,
    scopes: String,
    auto_register: bool,
    pkce_enable: bool,
}

impl Provider {
    fn label(&self) -> String {
        let name = self.name.trim();
        if name.is_empty() {
            self.op.trim().to_string()
        } else {
            name.to_string()
        }
    }

    fn secret_plain(&self, state: &AppState) -> String {
        if self.client_secret.is_empty() {
            return String::new();
        }
        state
            .secrets
            .decrypt(&self.client_secret)
            .unwrap_or_default()
    }

    fn effective_issuer(&self) -> String {
        let mut issuer = self.issuer.trim().trim_end_matches('/').to_string();
        if issuer.is_empty() && self.oauth_type.trim() == "google" {
            issuer = GOOGLE_ISSUER.to_string();
        }
        issuer
    }

    fn effective_scopes(&self) -> String {
        let scopes = self.scopes.trim();
        if !scopes.is_empty() {
            return scopes.to_string();
        }
        if self.oauth_type.trim() == "github" {
            "read:user user:email".to_string()
        } else {
            "openid profile email".to_string()
        }
    }

    fn identity(&self) -> (String, String) {
        let oauth_type = self
            .oauth_type
            .trim()
            .to_lowercase()
            .chars()
            .take(16)
            .collect::<String>();
        let issuer = self
            .effective_issuer()
            .chars()
            .take(255)
            .collect::<String>();
        (oauth_type, issuer)
    }

    fn require_ready(&self, state: &AppState) -> Result<(), OidcError> {
        let oauth_type = self.oauth_type.trim();
        if !SUPPORTED_TYPES.contains(&oauth_type) {
            return Err(OidcError("该登录方式的类型不受支持".to_string()));
        }
        if (oauth_type == "oidc" || oauth_type == "google") && self.effective_issuer().is_empty() {
            return Err(OidcError("该登录方式缺少 issuer 配置".to_string()));
        }
        if self.client_id.trim().is_empty() || self.secret_plain(state).trim().is_empty() {
            return Err(OidcError(
                "该登录方式缺少 client_id 或 client_secret".to_string(),
            ));
        }
        Ok(())
    }
}

/// 读取控制台保存的运行时 OIDC 配置（敏感项解密）；读不到返回空串。
fn runtime_setting(conn: &Connection, state: &AppState, key: &str) -> String {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM api_systemsetting WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match raw {
        None => String::new(),
        Some(v) if key == "oidc_client_secret" && !v.is_empty() => {
            match state.secrets.decrypt(&v) {
                Ok(plain) => plain.trim().to_string(),
                Err(_) => String::new(),
            }
        }
        Some(v) => v.trim().to_string(),
    }
}

fn oidc_config(conn: &Connection, state: &AppState) -> Option<OidcCfg> {
    let pick = |runtime: String, env_value: &str| -> String {
        if runtime.is_empty() {
            env_value.trim().to_string()
        } else {
            runtime
        }
    };
    let issuer = pick(
        runtime_setting(conn, state, "oidc_issuer"),
        &state.cfg.oidc_issuer,
    )
    .trim_end_matches('/')
    .to_string();
    let client_id = pick(
        runtime_setting(conn, state, "oidc_client_id"),
        &state.cfg.oidc_client_id,
    );
    let client_secret = pick(
        runtime_setting(conn, state, "oidc_client_secret"),
        &state.cfg.oidc_client_secret,
    );
    if issuer.is_empty() || client_id.is_empty() || client_secret.is_empty() {
        return None;
    }
    let label = pick(
        runtime_setting(conn, state, "oidc_label"),
        &state.cfg.oidc_button_label,
    );
    let label = if label.is_empty() {
        "OIDC".to_string()
    } else {
        label
    };
    let label = label.chars().take(32).collect::<String>();
    let scopes = if state.cfg.oidc_scopes.trim().is_empty() {
        "openid profile email".to_string()
    } else {
        state.cfg.oidc_scopes.trim().to_string()
    };
    Some(OidcCfg {
        issuer,
        client_id,
        client_secret,
        scopes,
        label,
    })
}

fn provider_cfg(provider: &Provider, state: &AppState) -> OidcCfg {
    OidcCfg {
        issuer: provider.effective_issuer(),
        client_id: provider.client_id.trim().to_string(),
        client_secret: provider.secret_plain(state).trim().to_string(),
        scopes: provider.effective_scopes(),
        label: provider.label(),
    }
}

fn load_enabled_provider_rows(conn: &Connection) -> Vec<Provider> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT op, name, oauth_type, client_id, client_secret, issuer, scopes, auto_register, pkce_enable FROM api_oauthprovider WHERE enabled = 1 ORDER BY sort, id",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok(Provider {
            legacy: false,
            op: r.get::<_, String>(0)?,
            name: r.get::<_, String>(1)?,
            oauth_type: r.get::<_, String>(2)?,
            client_id: r.get::<_, String>(3)?,
            client_secret: r.get::<_, String>(4)?,
            issuer: r.get::<_, String>(5)?,
            scopes: r.get::<_, String>(6)?,
            auto_register: r.get::<_, i64>(7)? != 0,
            pkce_enable: r.get::<_, i64>(8)? != 0,
        })
    }) else {
        return out;
    };
    for p in rows.flatten() {
        out.push(p);
    }
    out
}

/// 对应 oauth.providers()：数据库无任何 provider 行时才回退到单 IdP 配置。
fn load_providers(conn: &Connection, state: &AppState) -> Vec<Provider> {
    let rows = load_enabled_provider_rows(conn);
    if !rows.is_empty() {
        return rows;
    }
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM api_oauthprovider", [], |r| r.get(0))
        .unwrap_or(0);
    if total > 0 {
        return Vec::new();
    }
    match oidc_config(conn, state) {
        Some(cfg) => vec![Provider {
            legacy: true,
            op: cfg.label.chars().take(32).collect(),
            name: cfg.label.clone(),
            oauth_type: "oidc".to_string(),
            client_id: cfg.client_id,
            client_secret: cfg.client_secret,
            issuer: cfg.issuer,
            scopes: cfg.scopes,
            auto_register: state.cfg.oidc_auto_create,
            pkce_enable: true,
        }],
        None => Vec::new(),
    }
}

fn provider_for(conn: &Connection, state: &AppState, wanted: &str) -> Option<Provider> {
    let rows = load_providers(conn, state);
    if rows.is_empty() {
        return None;
    }
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return if rows.len() == 1 {
            Some(rows[0].clone())
        } else {
            None
        };
    }
    if let Some(row) = rows.iter().find(|p| p.op == wanted) {
        return Some(row.clone());
    }
    let matches: Vec<&Provider> = rows.iter().filter(|p| p.label() == wanted).collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

/// `/api/login-options`（客户端）：对应 oauth.login_options 的 providers() 列表。
/// 返回 (op, label)；不过滤 readiness（与 Python 一致）。
pub fn client_options(conn: &Connection, state: &AppState) -> Vec<(String, String)> {
    load_providers(conn, state)
        .into_iter()
        .map(|p| {
            let label = p.label();
            let op = if p.op.trim().is_empty() {
                label.clone()
            } else {
                p.op.clone()
            };
            (op, label)
        })
        .collect()
}

/// `/api/login-options` / 控制台登录页的第三方登录按钮列表。
/// 只暴露 op/type/显示名，不含任何密钥；未配置完整或已停用的 provider 不返回。
pub fn console_options(conn: &rusqlite::Connection) -> Vec<serde_json::Value> {
    let env_cfg = crate::config::Config::load().ok();
    let store = env_cfg.as_ref().map(|c| {
        crypto::SecretStore::new(
            &c.secret_key,
            &c.secret_encryption_key,
            &c.secret_encryption_old_keys,
        )
    });
    let rows = load_enabled_provider_rows(conn);
    let mut out = Vec::new();
    if !rows.is_empty() {
        for p in &rows {
            let secret = if p.client_secret.is_empty() {
                String::new()
            } else {
                match &store {
                    Some(s) => s.decrypt(&p.client_secret).unwrap_or_default(),
                    // 拿不到运行密钥时只能判断“存了密文”，视为已配置。
                    None => p.client_secret.clone(),
                }
            };
            if !provider_ready_values(p, &secret) {
                continue;
            }
            let label = p.label();
            let op = if p.op.trim().is_empty() {
                label.clone()
            } else {
                p.op.clone()
            };
            out.push(json!({ "op": op, "name": label, "type": p.oauth_type }));
        }
        return out;
    }
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM api_oauthprovider", [], |r| r.get(0))
        .unwrap_or(0);
    if total > 0 {
        return out;
    }
    let get = |key: &str| -> String {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM api_systemsetting WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        match raw {
            None => String::new(),
            Some(v) if key == "oidc_client_secret" && !v.is_empty() => match &store {
                Some(s) => s.decrypt(&v).unwrap_or_default().trim().to_string(),
                None => v,
            },
            Some(v) => v.trim().to_string(),
        }
    };
    let pick = |runtime: String, env_value: &str| -> String {
        if runtime.is_empty() {
            env_value.trim().to_string()
        } else {
            runtime
        }
    };
    let issuer = pick(
        get("oidc_issuer"),
        env_cfg
            .as_ref()
            .map(|c| c.oidc_issuer.as_str())
            .unwrap_or(""),
    )
    .trim_end_matches('/')
    .to_string();
    let client_id = pick(
        get("oidc_client_id"),
        env_cfg
            .as_ref()
            .map(|c| c.oidc_client_id.as_str())
            .unwrap_or(""),
    );
    let client_secret = pick(
        get("oidc_client_secret"),
        env_cfg
            .as_ref()
            .map(|c| c.oidc_client_secret.as_str())
            .unwrap_or(""),
    );
    if issuer.is_empty() || client_id.is_empty() || client_secret.is_empty() {
        return out;
    }
    let raw_label = pick(
        get("oidc_label"),
        env_cfg
            .as_ref()
            .map(|c| c.oidc_button_label.as_str())
            .unwrap_or(""),
    );
    let raw_label = if raw_label.is_empty() {
        "OIDC".to_string()
    } else {
        raw_label
    };
    let label = raw_label.chars().take(32).collect::<String>();
    out.push(json!({ "op": label, "name": label, "type": "oidc" }));
    out
}

fn provider_ready_values(p: &Provider, secret: &str) -> bool {
    let oauth_type = p.oauth_type.trim();
    if !SUPPORTED_TYPES.contains(&oauth_type) {
        return false;
    }
    if (oauth_type == "oidc" || oauth_type == "google") && p.effective_issuer().is_empty() {
        return false;
    }
    !p.client_id.trim().is_empty() && !secret.trim().is_empty()
}

// ---------------------------------------------------------------------------
// SSRF 防护：解析域名 -> 校验公网地址 -> 固定 IP 连接 -> 重定向逐跳校验
// ---------------------------------------------------------------------------

fn host_is_loopback(host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    h == "localhost" || h == "127.0.0.1" || h == "::1"
}

fn is_global_v4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    let (a, b, c) = (o[0], o[1], o[2]);
    if a == 0 || a == 10 || a == 127 {
        return false;
    }
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    if a == 169 && b == 254 {
        return false;
    }
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    if a == 192 && b == 168 {
        return false;
    }
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    if a == 192 && b == 88 && c == 99 {
        return false;
    }
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    if a >= 224 {
        return false;
    }
    true
}

fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_global_v4(v4);
            }
            let seg = v6.segments();
            if seg[0] == 0 {
                return false;
            }
            if (seg[0] & 0xfe00) == 0xfc00 {
                return false;
            }
            if (seg[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            if (seg[0] & 0xff00) == 0xff00 {
                return false;
            }
            if seg[0] == 0x2001 && seg[1] == 0x0db8 {
                return false;
            }
            // 其他特殊用途段：Teredo/ORCHID/Benchmarking 文档段、NAT64、丢弃段。
            if seg[0] == 0x2001 && matches!(seg[1], 0x0000 | 0x0010 | 0x0020 | 0x0002) {
                return false;
            }
            if seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
            {
                return false;
            }
            if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
                return false;
            }
            true
        }
    }
}

/// 解析并返回首个可安全连接的公网地址；后续连接只使用该地址。
async fn resolve_safe_ip(host: &str, allow_loopback: bool) -> Result<String, OidcError> {
    if host.is_empty() {
        return Err(OidcError("OIDC 地址缺少主机名".to_string()));
    }
    if allow_loopback && host_is_loopback(host) {
        return Ok(host.to_string());
    }
    let host_owned = host.to_string();
    let resolved = tokio::task::spawn_blocking(move || -> Result<Vec<IpAddr>, OidcError> {
        let target = if host_owned.contains(':') {
            format!("[{}]:0", host_owned)
        } else {
            format!("{}:0", host_owned)
        };
        let addrs = target
            .to_socket_addrs()
            .map_err(|_| OidcError(format!("无法解析 OIDC 主机：{}", host_owned)))?;
        Ok(addrs.map(|a| a.ip()).collect())
    })
    .await
    .map_err(|e| OidcError(format!("OIDC 请求失败：{}", e)))??;
    if resolved.is_empty() {
        return Err(OidcError(format!("无法解析 OIDC 主机：{}", host)));
    }
    for ip in resolved {
        if is_global_ip(ip) {
            return Ok(ip.to_string());
        }
    }
    Err(OidcError("OIDC 地址不允许指向内网或保留地址".to_string()))
}

async fn validate_url(
    state: &AppState,
    url: &str,
    resolve: bool,
) -> Result<reqwest::Url, OidcError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| OidcError("OIDC 地址非法".to_string()))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host_raw = parsed.host_str().unwrap_or("").to_string();
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if scheme == "https" {
        // ok
    } else if scheme == "http" && state.cfg.debug && host_is_loopback(&host) {
        // 调试模式允许本机 HTTP
    } else {
        return Err(OidcError("OIDC 地址必须使用 HTTPS".to_string()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(OidcError("OIDC 地址不能包含用户名或密码".to_string()));
    }
    if host.is_empty() {
        return Err(OidcError("OIDC 地址缺少主机名".to_string()));
    }
    if resolve {
        resolve_safe_ip(&host, scheme == "http").await?;
    }
    Ok(parsed)
}

fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn encode_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 构造一个禁用自动重定向、固定解析 IP 的客户端（TLS SNI/证书仍用原主机名）。
async fn pinned_client(url: &reqwest::Url) -> Result<reqwest::Client, OidcError> {
    let scheme = url.scheme().to_string();
    let host_raw = url.host_str().unwrap_or("").to_string();
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url
        .port_or_known_default()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
        .no_proxy();
    if scheme == "https" {
        let ip_text = resolve_safe_ip(&host, false).await?;
        let addr_text = if ip_text.contains(':') {
            format!("[{}]:{}", ip_text, port)
        } else {
            format!("{}:{}", ip_text, port)
        };
        let addr: SocketAddr = addr_text
            .parse()
            .map_err(|_| OidcError("OIDC 主机地址非法".to_string()))?;
        builder = builder.resolve(&host, addr);
    }
    builder
        .build()
        .map_err(|e| OidcError(format!("OIDC 请求失败：{}", e)))
}

/// OIDC 侧 HTTP JSON：SSRF 校验 + IP 固定 + 手动跟随并逐跳校验重定向 + 8s 超时 + 1MB 上限。
async fn http_json_oidc(
    state: &AppState,
    url: &str,
    data: Option<&[(String, String)]>,
    headers: &[(String, String)],
) -> Result<Value, OidcError> {
    let mut current = validate_url(state, url, true).await?;
    let mut method = if data.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let mut body: Option<String> = data.map(encode_pairs);
    let mut hdrs: Vec<(String, String)> = headers.to_vec();
    for _ in 0..10 {
        let client = pinned_client(&current).await?;
        let mut rb = client
            .request(method.clone(), current.clone())
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS));
        for (k, v) in &hdrs {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if let Some(b) = &body {
            rb = rb
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(b.clone());
        }
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => return Err(OidcError(format!("OIDC 请求失败：{}", e))),
        };
        let status = resp.status();
        let code = status.as_u16();
        if matches!(code, 301 | 302 | 303 | 307 | 308) {
            if let Some(location) = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                let next = current
                    .join(location)
                    .map_err(|_| OidcError("OIDC 地址非法".to_string()))?;
                validate_url(state, next.as_str(), true).await?;
                if next.origin() != current.origin() {
                    // 跨源重定向不得把 Authorization 带给新主机，也不得把带凭据的请求体重放过去。
                    hdrs.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
                    if matches!(code, 307 | 308) && body.is_some() {
                        return Err(OidcError("OIDC 重定向非法".to_string()));
                    }
                }
                if code == 303 || ((code == 301 || code == 302) && method == Method::POST) {
                    method = Method::GET;
                    body = None;
                    hdrs.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
                }
                current = next;
                continue;
            }
        }
        if code >= 400 {
            // 错误正文只读前 1024 字节，避免恶意端点用超大错误页耗尽内存。
            let mut resp = resp;
            let mut bytes: Vec<u8> = Vec::new();
            while bytes.len() < 1024 {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        let take = (1024 - bytes.len()).min(chunk.len());
                        bytes.extend_from_slice(&chunk[..take]);
                        if take < chunk.len() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            let slice = &bytes[..];
            let raw = String::from_utf8_lossy(slice);
            // 上游错误正文只落服务端日志，不回显给浏览器（避免被上游注入内容）。
            eprintln!(
                "OIDC upstream HTTP {}: {}",
                code,
                raw.chars().take(300).collect::<String>()
            );
            return Err(OidcError(format!("OIDC 请求失败：HTTP {}", code)));
        }
        if let Some(len) = resp.content_length() {
            if len > HTTP_MAX_BYTES as u64 {
                return Err(OidcError("OIDC 返回内容过大".to_string()));
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| OidcError(format!("OIDC 请求失败：{}", e)))?;
        if bytes.len() > HTTP_MAX_BYTES {
            return Err(OidcError("OIDC 返回内容过大".to_string()));
        }
        return serde_json::from_slice::<Value>(&bytes)
            .map_err(|_| OidcError("OIDC 返回内容不是 JSON".to_string()));
    }
    Err(OidcError("OIDC 请求失败：重定向次数过多".to_string()))
}

/// GitHub OAuth 侧 HTTP JSON：对齐 oauth._json_request（复用 state.http，8s 超时）。
async fn http_json_oauth(
    state: &AppState,
    url: &str,
    data: Option<&[(String, String)]>,
    headers: &[(String, String)],
) -> Result<Value, OidcError> {
    let method = if data.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let mut rb = state
        .http
        .request(method, url)
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
        .header("Accept", "application/json")
        .header("User-Agent", "rustdesk-api-server");
    for (k, v) in headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if let Some(pairs) = data {
        rb = rb.form(pairs);
    }
    let resp = rb
        .send()
        .await
        .map_err(|e| OidcError(format!("第三方登录请求失败：{}", e)))?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        let bytes = resp.bytes().await.unwrap_or_default();
        let raw = String::from_utf8_lossy(&bytes);
        eprintln!(
            "OIDC upstream HTTP {}: {}",
            status.as_u16(),
            raw.chars().take(300).collect::<String>()
        );
        return Err(OidcError(format!(
            "第三方登录请求失败：HTTP {}",
            status.as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| OidcError(format!("第三方登录请求失败：{}", e)))?;
    serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| OidcError("第三方登录返回内容不是 JSON".to_string()))
}

// ---------------------------------------------------------------------------
// 小工具：JSON 取值
// ---------------------------------------------------------------------------

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// str(claims.get(key) or "") 的近似。
fn claim_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

/// str(data.get(key) or "")：缺失/null/false/0/空串 -> ""。
fn json_truthy_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Array(a)) if !a.is_empty() => v.map(|x| x.to_string()).unwrap_or_default(),
        Some(Value::Object(o)) if !o.is_empty() => v.map(|x| x.to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

fn claim_flag(claims: &Value, key: &str) -> bool {
    match claims.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f == 1.0).unwrap_or(false),
        Some(Value::String(s)) => matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes"),
        _ => false,
    }
}

fn to_i64_lenient(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn older_than(now_dt: &LocalDateTime, ts: &str, secs: i64) -> bool {
    match parse_dt(ts) {
        Some(dt) => (*now_dt - dt).whole_seconds() > secs,
        None => false,
    }
}

// ---------------------------------------------------------------------------
// RSA PKCS#1 v1.5 验签（不引入额外依赖）
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct Big {
    /// 小端 32 位 limb，不含高位 0。
    d: Vec<u32>,
}

impl Big {
    fn zero() -> Big {
        Big { d: Vec::new() }
    }

    fn from_be(bytes: &[u8]) -> Big {
        let mut d = Vec::new();
        let mut i = bytes.len();
        while i > 0 {
            let start = i.saturating_sub(4);
            let mut v: u32 = 0;
            for b in &bytes[start..i] {
                v = (v << 8) | (*b as u32);
            }
            d.push(v);
            i = start;
        }
        let mut out = Big { d };
        out.trim();
        out
    }

    fn trim(&mut self) {
        while let Some(&0) = self.d.last() {
            self.d.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.d.is_empty()
    }

    fn bit_len(&self) -> usize {
        match self.d.last() {
            None => 0,
            Some(&top) => (self.d.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    fn cmp_big(&self, other: &Big) -> std::cmp::Ordering {
        if self.d.len() != other.d.len() {
            return self.d.len().cmp(&other.d.len());
        }
        for i in (0..self.d.len()).rev() {
            if self.d[i] != other.d[i] {
                return self.d[i].cmp(&other.d[i]);
            }
        }
        std::cmp::Ordering::Equal
    }

    fn sub_assign(&mut self, other: &Big) {
        let mut borrow: i64 = 0;
        for i in 0..self.d.len() {
            let a = self.d[i] as i64;
            let b = *other.d.get(i).unwrap_or(&0) as i64;
            let mut v = a - b - borrow;
            if v < 0 {
                v += 1i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            self.d[i] = v as u32;
        }
        self.trim();
    }

    fn shl1_add(&mut self, bit: bool) {
        let mut carry: u32 = if bit { 1 } else { 0 };
        for limb in self.d.iter_mut() {
            let new_carry = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = new_carry;
        }
        if carry != 0 {
            self.d.push(carry);
        }
    }

    fn mul(&self, other: &Big) -> Big {
        if self.is_zero() || other.is_zero() {
            return Big::zero();
        }
        let mut out = vec![0u32; self.d.len() + other.d.len()];
        for i in 0..self.d.len() {
            let mut carry: u64 = 0;
            for j in 0..other.d.len() {
                let cur = out[i + j] as u64 + (self.d[i] as u64) * (other.d[j] as u64) + carry;
                out[i + j] = cur as u32;
                carry = cur >> 32;
            }
            let mut k = i + other.d.len();
            while carry > 0 && k < out.len() {
                let cur = out[k] as u64 + carry;
                out[k] = cur as u32;
                carry = cur >> 32;
                k += 1;
            }
        }
        let mut b = Big { d: out };
        b.trim();
        b
    }

    fn rem(&self, m: &Big) -> Big {
        let mut r = Big::zero();
        for i in (0..self.bit_len()).rev() {
            let bit = ((self.d[i / 32] >> (i % 32)) & 1) == 1;
            r.shl1_add(bit);
            if r.cmp_big(m) != std::cmp::Ordering::Less {
                r.sub_assign(m);
            }
        }
        r
    }

    fn modpow(&self, exp: &Big, m: &Big) -> Big {
        let mut result = Big::from_be(&[1]);
        let mut base = self.rem(m);
        for i in 0..exp.bit_len() {
            let bit = ((exp.d[i / 32] >> (i % 32)) & 1) == 1;
            if bit {
                result = result.mul(&base).rem(m);
            }
            base = base.mul(&base).rem(m);
        }
        result
    }

    fn to_be_bytes(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for i in 0..len {
            let limb = i / 4;
            let byte = i % 4;
            if limb < self.d.len() {
                out[len - 1 - i] = ((self.d[limb] >> (byte * 8)) & 0xff) as u8;
            }
        }
        out
    }
}

const DIGEST_INFO_SHA256: &[u8] = &[
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];
const DIGEST_INFO_SHA384: &[u8] = &[
    0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05,
    0x00, 0x04, 0x30,
];
const DIGEST_INFO_SHA512: &[u8] = &[
    0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03, 0x05,
    0x00, 0x04, 0x40,
];

fn rsa_verify(
    jwk: &Value,
    alg: &str,
    signing_input: &[u8],
    signature: &[u8],
) -> Result<bool, OidcError> {
    if jwk.get("kty").and_then(|v| v.as_str()) != Some("RSA") {
        return Err(OidcError("不支持的 ID Token 签名密钥类型".to_string()));
    }
    let n_text = jwk.get("n").and_then(|v| v.as_str()).unwrap_or("");
    let e_text = jwk.get("e").and_then(|v| v.as_str()).unwrap_or("");
    let n_bytes =
        crypto::b64url_decode(n_text).map_err(|_| OidcError("OIDC JWKS 公钥非法".to_string()))?;
    let e_bytes =
        crypto::b64url_decode(e_text).map_err(|_| OidcError("OIDC JWKS 公钥非法".to_string()))?;
    let n = Big::from_be(&n_bytes);
    let e = Big::from_be(&e_bytes);
    // 公钥合法性：n 至少 2048 位；e 为不小于 3 的奇数且小于 n（防退化模数/偶数指数）。
    let e_odd = e_bytes.last().map(|b| b & 1 == 1).unwrap_or(false);
    let e_small = e.cmp_big(&Big::from_be(&[3])) == std::cmp::Ordering::Less;
    if n.is_zero()
        || e.is_zero()
        || n.bit_len() < 2048
        || !e_odd
        || e_small
        || e.cmp_big(&n) != std::cmp::Ordering::Less
    {
        return Err(OidcError("OIDC JWKS 公钥非法".to_string()));
    }
    let k = n.bit_len().div_ceil(8);
    if signature.len() > k {
        return Ok(false);
    }
    let (digest, prefix): (Vec<u8>, &[u8]) = match alg {
        "RS256" => (Sha256::digest(signing_input).to_vec(), DIGEST_INFO_SHA256),
        "RS384" => (Sha384::digest(signing_input).to_vec(), DIGEST_INFO_SHA384),
        "RS512" => (Sha512::digest(signing_input).to_vec(), DIGEST_INFO_SHA512),
        _ => return Err(OidcError("不支持的 ID Token 签名算法".to_string())),
    };
    if k < prefix.len() + digest.len() + 11 {
        return Ok(false);
    }
    let m = Big::from_be(signature).modpow(&e, &n);
    let em = m.to_be_bytes(k);
    let mut expected = Vec::with_capacity(k);
    expected.push(0x00);
    expected.push(0x01);
    expected.extend(std::iter::repeat_n(
        0xffu8,
        k - 3 - prefix.len() - digest.len(),
    ));
    expected.push(0x00);
    expected.extend_from_slice(prefix);
    expected.extend_from_slice(&digest);
    Ok(expected == em)
}

// ---------------------------------------------------------------------------
// OIDC discovery / token / JWT
// ---------------------------------------------------------------------------

fn random_token_urlsafe(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut buf);
    crypto::b64url(&buf)
}

fn redirect_uri(state: &AppState, api_domain: &str) -> Result<String, OidcError> {
    let configured = state.cfg.oidc_redirect_uri.trim();
    if !configured.is_empty() {
        return Ok(configured.to_string());
    }
    let base = api_domain.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(OidcError(
            "无法确定 OIDC 回调地址，请设置 OIDC_REDIRECT_URI".to_string(),
        ));
    }
    Ok(format!("{}/api/oidc/callback", base))
}

async fn discovery(state: &AppState, cfg: &OidcCfg) -> Result<Value, OidcError> {
    let cache_key = format!("oidc:discovery:{}", cfg.issuer);
    if let Some(v) = state.cache_get_json(&cache_key) {
        if v.is_object() {
            return Ok(v);
        }
    }
    let url = format!("{}/.well-known/openid-configuration", cfg.issuer);
    let meta = http_json_oidc(state, &url, None, &[]).await?;
    let auth_endpoint = meta
        .get("authorization_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let token_endpoint = meta
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if auth_endpoint.is_empty() || token_endpoint.is_empty() {
        return Err(OidcError(
            "OIDC discovery 缺少 authorization_endpoint 或 token_endpoint".to_string(),
        ));
    }
    for key in [
        "authorization_endpoint",
        "token_endpoint",
        "userinfo_endpoint",
        "jwks_uri",
    ] {
        if let Some(endpoint) = meta.get(key).and_then(|v| v.as_str()) {
            if !endpoint.is_empty() {
                validate_url(state, endpoint, false).await?;
            }
        }
    }
    state.cache_set_json(&cache_key, &meta, DISCOVERY_CACHE_SECONDS);
    Ok(meta)
}

async fn authorization_url(
    state: &AppState,
    cfg: &OidcCfg,
    callback: &str,
    state_tok: &str,
    verifier: &str,
) -> Result<String, OidcError> {
    let meta = discovery(state, cfg).await?;
    let endpoint = meta
        .get("authorization_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let challenge = crypto::b64url(&Sha256::digest(verifier.as_bytes()));
    let pairs: Vec<(String, String)> = vec![
        ("response_type".to_string(), "code".to_string()),
        ("client_id".to_string(), cfg.client_id.clone()),
        ("redirect_uri".to_string(), callback.to_string()),
        ("scope".to_string(), cfg.scopes.clone()),
        ("state".to_string(), state_tok.to_string()),
        ("nonce".to_string(), state_tok.to_string()),
        ("code_challenge".to_string(), challenge),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ];
    let sep = if endpoint.contains('?') { "&" } else { "?" };
    Ok(format!("{}{}{}", endpoint, sep, encode_pairs(&pairs)))
}

async fn exchange_code(
    state: &AppState,
    cfg: &OidcCfg,
    code: &str,
    callback: &str,
    verifier: &str,
) -> Result<Value, OidcError> {
    let meta = discovery(state, cfg).await?;
    let endpoint = meta
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut payload: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), code.to_string()),
        ("redirect_uri".to_string(), callback.to_string()),
        ("client_id".to_string(), cfg.client_id.clone()),
        ("client_secret".to_string(), cfg.client_secret.clone()),
    ];
    if !verifier.is_empty() {
        payload.push(("code_verifier".to_string(), verifier.to_string()));
    }
    http_json_oidc(state, &endpoint, Some(&payload), &[]).await
}

async fn jwks(state: &AppState, meta: &Value) -> Result<Vec<Value>, OidcError> {
    let uri = meta
        .get("jwks_uri")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if uri.is_empty() {
        return Err(OidcError(
            "OIDC discovery 缺少 jwks_uri，无法校验 ID Token".to_string(),
        ));
    }
    validate_url(state, &uri, false).await?;
    let cache_key = format!("oidc:jwks:{}", uri);
    if let Some(Value::Array(arr)) = state.cache_get_json(&cache_key) {
        if !arr.is_empty() {
            return Ok(arr);
        }
    }
    let data = http_json_oidc(state, &uri, None, &[]).await?;
    let keys = data
        .get("keys")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if keys.is_empty() {
        return Err(OidcError("OIDC JWKS 为空".to_string()));
    }
    state.cache_set_json(
        &cache_key,
        &Value::Array(keys.clone()),
        DISCOVERY_CACHE_SECONDS,
    );
    Ok(keys)
}

fn jwt_parts(token: &str) -> Result<(Value, Value, Vec<u8>), OidcError> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(OidcError("ID Token 格式非法".to_string()));
    }
    let decode_json = |part: &str| -> Option<Value> {
        let bytes = crypto::b64url_decode(part).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        serde_json::from_str::<Value>(&text).ok()
    };
    let header = decode_json(parts[0]);
    let claims = decode_json(parts[1]);
    let signature = crypto::b64url_decode(parts[2]);
    let (Some(header), Some(claims), Ok(signature)) = (header, claims, signature) else {
        return Err(OidcError("ID Token 无法解析".to_string()));
    };
    if !header.is_object() || !claims.is_object() {
        return Err(OidcError("ID Token 内容非法".to_string()));
    }
    Ok((header, claims, signature))
}

async fn verify_id_token(
    state: &AppState,
    cfg: &OidcCfg,
    token: &str,
    nonce: Option<&str>,
    meta: &Value,
) -> Result<Value, OidcError> {
    let (header, claims, signature) = jwt_parts(token)?;
    let alg = header
        .get("alg")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !matches!(alg.as_str(), "RS256" | "RS384" | "RS512") {
        return Err(OidcError("不支持的 ID Token 签名算法".to_string()));
    }
    let keys = jwks(state, meta).await?;
    let kid = header.get("kid").cloned();
    let mut candidates: Vec<&Value> = keys
        .iter()
        .filter(|k| k.is_object() && k.get("kty").and_then(|v| v.as_str()) == Some("RSA"))
        .collect();
    let kid_truthy = kid.as_ref().map(truthy).unwrap_or(false);
    if kid_truthy {
        let kid_value = kid.clone().unwrap_or(Value::Null);
        candidates.retain(|k| k.get("kid") == Some(&kid_value));
    } else if candidates.len() != 1 {
        return Err(OidcError("ID Token 缺少 kid，无法选择签名密钥".to_string()));
    }
    if candidates.is_empty() {
        return Err(OidcError("OIDC JWKS 中找不到匹配的签名密钥".to_string()));
    }
    let signing_input = token.split('.').take(2).collect::<Vec<_>>().join(".");
    let mut verified = false;
    for jwk in &candidates {
        if rsa_verify(jwk, &alg, signing_input.as_bytes(), &signature)? {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(OidcError("ID Token 签名校验失败".to_string()));
    }
    let issuer = claim_string(claims.get("iss"));
    if issuer.trim_end_matches('/') != cfg.issuer.trim_end_matches('/') {
        return Err(OidcError("ID Token 的 issuer 不匹配".to_string()));
    }
    let aud_list: Vec<String> = match claims.get("aud") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    };
    if !aud_list.iter().any(|a| a == &cfg.client_id) {
        return Err(OidcError("ID Token 的 audience 不匹配".to_string()));
    }
    // 多受众时 OIDC Core 要求用 azp 指明本客户端；azp 存在就必须等于 client_id。
    if let Some(azp_value) = claims.get("azp").filter(|v| !v.is_null()) {
        if claim_string(Some(azp_value)) != cfg.client_id {
            return Err(OidcError("ID Token 的 azp 不匹配".to_string()));
        }
    } else {
        let mut distinct: Vec<&str> = Vec::new();
        for a in &aud_list {
            if !distinct.contains(&a.as_str()) {
                distinct.push(a.as_str());
            }
        }
        if distinct.len() > 1 {
            return Err(OidcError("ID Token 缺少 azp".to_string()));
        }
    }
    // now() 是 UTC+8 朴素时间；JWT 的 exp/iat 是 Unix 时间戳，必须用真实 UTC 钟而非把本地时间当 UTC。
    let now_ts = time::OffsetDateTime::now_utc().unix_timestamp();
    let expires = to_i64_lenient(claims.get("exp"))
        .ok_or_else(|| OidcError("ID Token 缺少过期时间".to_string()))?;
    if expires < now_ts - JWT_LEEWAY_SECONDS {
        return Err(OidcError("ID Token 已过期".to_string()));
    }
    if let Some(nbf_value) = claims.get("nbf") {
        if !nbf_value.is_null() {
            let not_before = to_i64_lenient(Some(nbf_value))
                .ok_or_else(|| OidcError("ID Token 生效时间非法".to_string()))?;
            if not_before > now_ts + JWT_LEEWAY_SECONDS {
                return Err(OidcError("ID Token 尚未生效".to_string()));
            }
        }
    }
    if let Some(issued_value) = claims.get("iat") {
        if !issued_value.is_null() {
            let issued = to_i64_lenient(Some(issued_value))
                .ok_or_else(|| OidcError("ID Token 签发时间非法".to_string()))?;
            if issued > now_ts + JWT_LEEWAY_SECONDS {
                return Err(OidcError("ID Token 签发时间非法".to_string()));
            }
        }
    }
    if let Some(expected_nonce) = nonce {
        if claim_string(claims.get("nonce")) != expected_nonce {
            return Err(OidcError("ID Token 的 nonce 不匹配".to_string()));
        }
    }
    if claim_string(claims.get("sub")).trim().is_empty() {
        return Err(OidcError("ID Token 缺少 sub 声明".to_string()));
    }
    Ok(claims)
}

async fn oidc_fetch_claims(
    state: &AppState,
    cfg: &OidcCfg,
    tokens: &Value,
    nonce: Option<&str>,
) -> Result<Value, OidcError> {
    let meta = discovery(state, cfg).await?;
    let mut claims = Map::new();
    if let Some(id_token) = tokens.get("id_token").and_then(|v| v.as_str()) {
        if !id_token.is_empty() {
            let verified = verify_id_token(state, cfg, id_token, nonce, &meta).await?;
            if let Some(obj) = verified.as_object() {
                claims.extend(obj.clone());
            }
        }
    }
    let endpoint = meta
        .get("userinfo_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !endpoint.is_empty() && !access_token.is_empty() {
        let headers = vec![(
            "Authorization".to_string(),
            format!("Bearer {}", access_token),
        )];
        let userinfo = http_json_oidc(state, endpoint, None, &headers).await?;
        let Some(uobj) = userinfo.as_object() else {
            return Err(OidcError("OIDC userinfo 返回内容非法".to_string()));
        };
        let claim_sub = claims.get("sub").map(truthy).unwrap_or(false);
        let user_sub = uobj.get("sub").map(truthy).unwrap_or(false);
        if claim_sub && user_sub && claims.get("sub") != uobj.get("sub") {
            return Err(OidcError(
                "OIDC userinfo 与 ID Token 的 sub 不一致".to_string(),
            ));
        }
        claims.extend(uobj.clone());
    }
    let has_sub = claims.get("sub").map(truthy).unwrap_or(false);
    if !has_sub {
        return Err(OidcError("OIDC 未返回 sub 声明，无法建立账号".to_string()));
    }
    Ok(Value::Object(claims))
}

// ---------------------------------------------------------------------------
// GitHub / OAuth provider 流程
// ---------------------------------------------------------------------------

async fn github_profile(
    state: &AppState,
    provider: &Provider,
    code: &str,
    callback: &str,
) -> Result<Value, OidcError> {
    let cfg = provider_cfg(provider, state);
    let token_data: Vec<(String, String)> = vec![
        ("client_id".to_string(), cfg.client_id.clone()),
        ("client_secret".to_string(), cfg.client_secret.clone()),
        ("code".to_string(), code.to_string()),
        ("redirect_uri".to_string(), callback.to_string()),
    ];
    let tokens = http_json_oauth(state, GITHUB_TOKEN_URL, Some(&token_data), &[]).await?;
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if access_token.is_empty() {
        return Err(OidcError("GitHub 未返回 access_token".to_string()));
    }
    let headers = vec![(
        "Authorization".to_string(),
        format!("Bearer {}", access_token),
    )];
    let profile = http_json_oauth(state, GITHUB_USER_URL, None, &headers).await?;
    let openid = json_truthy_string(profile.get("id")).trim().to_string();
    if openid.is_empty() {
        return Err(OidcError("GitHub 未返回用户 ID".to_string()));
    }
    let mut email = claim_string(profile.get("email")).trim().to_string();
    let mut verified = !email.is_empty();
    if email.is_empty() {
        let emails = http_json_oauth(state, GITHUB_EMAILS_URL, None, &headers).await?;
        if let Some(arr) = emails.as_array() {
            let chosen = arr
                .iter()
                .find(|item| item.get("primary").map(truthy).unwrap_or(false))
                .or_else(|| {
                    arr.iter()
                        .find(|item| item.get("verified").map(truthy).unwrap_or(false))
                });
            if let Some(chosen) = chosen {
                email = claim_string(chosen.get("email")).trim().to_string();
                verified = chosen.get("verified").map(truthy).unwrap_or(false);
            }
        }
    }
    let login = claim_string(profile.get("login")).trim().to_string();
    let name = claim_string(profile.get("name")).trim().to_string();
    let picture = claim_string(profile.get("avatar_url")).trim().to_string();
    Ok(json!({
        "sub": openid,
        "email": email,
        "email_verified": verified,
        "preferred_username": login,
        "name": name,
        "picture": picture,
    }))
}

async fn fetch_claims(
    state: &AppState,
    provider: &Provider,
    code: &str,
    callback: &str,
    verifier: &str,
    nonce: Option<&str>,
) -> Result<Value, FlowError> {
    if provider.oauth_type.trim() == "github" {
        return Ok(github_profile(state, provider, code, callback).await?);
    }
    provider.require_ready(state)?;
    let cfg = provider_cfg(provider, state);
    let tokens = exchange_code(state, &cfg, code, callback, verifier).await?;
    Ok(oidc_fetch_claims(state, &cfg, &tokens, nonce).await?)
}

async fn begin_auth(
    state: &AppState,
    provider: &Provider,
    api_domain: &str,
) -> Result<(String, String, String), OidcError> {
    provider.require_ready(state)?;
    let cfg = provider_cfg(provider, state);
    let callback = redirect_uri(state, api_domain)?;
    let state_tok = crypto::generate_token();
    let verifier = if provider.pkce_enable {
        random_token_urlsafe(64)
    } else {
        String::new()
    };
    if provider.oauth_type.trim() == "github" {
        let pairs: Vec<(String, String)> = vec![
            ("client_id".to_string(), cfg.client_id.clone()),
            ("redirect_uri".to_string(), callback),
            ("scope".to_string(), cfg.scopes.clone()),
            ("state".to_string(), state_tok.clone()),
            ("allow_signup".to_string(), "true".to_string()),
        ];
        let url = format!("{}?{}", GITHUB_AUTHORIZE_URL, encode_pairs(&pairs));
        return Ok((state_tok, verifier, url));
    }
    let url = authorization_url(state, &cfg, &callback, &state_tok, &verifier).await?;
    Ok((state_tok, verifier, url))
}

// ---------------------------------------------------------------------------
// 账号解析（绑定 / 自动注册）
// ---------------------------------------------------------------------------

fn username_from_claims(state: &AppState, claims: &Value) -> String {
    let configured = state.cfg.oidc_username_claim.trim();
    let configured = if configured.is_empty() {
        "preferred_username"
    } else {
        configured
    };
    let keys = [configured, "preferred_username", "email", "name", "sub"];
    let mut raw = String::new();
    for key in keys {
        if key.is_empty() {
            continue;
        }
        if let Some(value) = claims.get(key) {
            if truthy(value) {
                raw = claim_string(Some(value));
                break;
            }
        }
    }
    if let Some(idx) = raw.find('@') {
        raw.truncate(idx);
    }
    let filtered: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .collect();
    let filtered = filtered.trim_matches(|c| c == '.' || c == '_' || c == '-');
    let out: String = filtered.chars().take(40).collect();
    if out.is_empty() {
        let mut b = [0u8; 3];
        rand::thread_rng().fill_bytes(&mut b);
        format!("oidc-{}", hex::encode(b))
    } else {
        out
    }
}

fn unique_username(conn: &Connection, base: &str) -> String {
    let mut candidate: String = base.chars().take(50).collect();
    let mut index = 1;
    loop {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM api_userprofile WHERE username = ?1",
                params![candidate],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            return candidate;
        }
        let suffix = format!("-{}", index);
        let keep = 50usize.saturating_sub(suffix.chars().count());
        let prefix: String = base.chars().take(keep).collect();
        candidate = format!("{}{}", prefix, suffix);
        index += 1;
    }
}

fn allow_registration(conn: &Connection, state: &AppState) -> bool {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM api_systemsetting WHERE key = 'allow_registration'",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match raw {
        None => state.cfg.allow_registration,
        Some(v) => matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
    }
}

fn touch_profile(conn: &Connection, user: &User, claims: &Value) -> Result<(), FlowError> {
    let display: String = claim_string(claims.get("name"))
        .trim()
        .chars()
        .take(64)
        .collect();
    let email: String = claim_string(claims.get("email")).trim().to_string();
    let verified = claim_flag(claims, "email_verified");
    if !display.is_empty() && user.display_name.is_empty() {
        conn.execute(
            "UPDATE api_userprofile SET display_name = ?1 WHERE id = ?2",
            params![display, user.id],
        )
        .map_err(db_err)?;
    }
    if !email.is_empty() && verified && user.email.is_empty() {
        let email: String = email.chars().take(128).collect();
        conn.execute(
            "UPDATE api_userprofile SET email = ?1 WHERE id = ?2",
            params![email, user.id],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn is_constraint(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(err, _) if err.code == ErrorCode::ConstraintViolation)
}

fn resolve_user(
    conn: &Connection,
    state: &AppState,
    provider: &Provider,
    claims: &Value,
) -> Result<User, FlowError> {
    let openid = claim_string(claims.get("sub")).trim().to_string();
    if openid.is_empty() {
        return Err(FlowError::Oidc(
            "第三方账号未返回主体标识，无法建立登录".to_string(),
        ));
    }
    let (oauth_type, issuer) = provider.identity();
    let mut link: Option<i64> = conn
        .query_row(
            "SELECT user_id FROM api_useroauth WHERE op = ?1 AND oauth_type = ?2 AND issuer = ?3 AND openid = ?4 LIMIT 1",
            params![provider.op.as_str(), oauth_type.as_str(), issuer.as_str(), openid.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if link.is_none() && provider.legacy {
        // 旧版单 IdP 数据可能还没写 identity；仅环境变量回退提供方允许原地补齐。
        let legacy_link: Option<(i64, i64)> = conn
            .query_row(
                "SELECT id, user_id FROM api_useroauth WHERE op = ?1 AND openid = ?2 AND oauth_type = '' AND issuer = '' LIMIT 1",
                params![provider.op.as_str(), openid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((link_id, user_id)) = legacy_link {
            conn.execute(
                "UPDATE api_useroauth SET oauth_type = ?1, issuer = ?2 WHERE id = ?3",
                params![oauth_type.as_str(), issuer.as_str(), link_id],
            )
            .map_err(db_err)?;
            link = Some(user_id);
        }
    }
    if let Some(user_id) = link {
        let user = get_user(conn, user_id)
            .ok_or_else(|| FlowError::Internal("oauth link user missing".to_string()))?;
        if !user.is_active {
            return Err(FlowError::Oidc("该账号已被禁用".to_string()));
        }
        touch_profile(conn, &user, claims)?;
        return Ok(user);
    }
    if provider.legacy {
        // 历史单 IdP 部署：账号上可能已写有 oidc_subject，命中后补一条绑定记录。
        let legacy_uid: Option<i64> = conn
            .query_row(
                "SELECT id FROM api_userprofile WHERE oidc_subject = ?1 LIMIT 1",
                params![openid.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(user_id) = legacy_uid {
            let user = get_user(conn, user_id)
                .ok_or_else(|| FlowError::Internal("legacy user missing".to_string()))?;
            if !user.is_active {
                return Err(FlowError::Oidc("该账号已被禁用".to_string()));
            }
            conn.execute(
                "INSERT OR IGNORE INTO api_useroauth (op, openid, created_at, user_id, issuer, oauth_type) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![provider.op.as_str(), openid.as_str(), fmt_dt(&now()), user_id, issuer.as_str(), oauth_type.as_str()],
            )
            .map_err(db_err)?;
            touch_profile(conn, &user, claims)?;
            return Ok(user);
        }
    }
    if !provider.auto_register {
        return Err(FlowError::Oidc(
            "该第三方账号尚未注册，请联系管理员开通。".to_string(),
        ));
    }
    if !allow_registration(conn, state) {
        return Err(FlowError::Oidc(
            "管理员已关闭自助注册，无法通过第三方登录创建账号，请联系管理员开通。".to_string(),
        ));
    }
    let username = unique_username(conn, &username_from_claims(state, claims));
    let display: String = claim_string(claims.get("name"))
        .trim()
        .chars()
        .take(64)
        .collect();
    let email_raw = claim_string(claims.get("email")).trim().to_string();
    let email: String = if claim_flag(claims, "email_verified") {
        email_raw.chars().take(128).collect()
    } else {
        String::new()
    };
    let oidc_subject: String = if oauth_type == "oidc" || oauth_type == "google" {
        openid.chars().take(255).collect()
    } else {
        String::new()
    };
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| FlowError::Internal(e.to_string()))?;
    let created: Result<i64, rusqlite::Error> = (|| {
        conn.execute(
            "INSERT INTO api_userprofile (password, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject) VALUES ('', 0, ?1, '', '', 1, '', '', 1, 0, '', ?2, ?3, '', 1, '', ?4)",
            params![username.as_str(), display.as_str(), email.as_str(), oidc_subject.as_str()],
        )?;
        let uid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO api_useroauth (op, openid, created_at, user_id, issuer, oauth_type) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![provider.op.as_str(), openid.as_str(), fmt_dt(&now()), uid, issuer.as_str(), oauth_type.as_str()],
        )?;
        Ok(uid)
    })();
    match created {
        Ok(uid) => {
            let _ = conn.execute_batch("COMMIT");
            get_user(conn, uid).ok_or_else(|| FlowError::Internal("new user missing".to_string()))
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            if is_constraint(&e) {
                // 同一第三方身份的两个首次回调并发：唯一约束阻止重复绑定，改用已成功的那个账号。
                let linked: Option<i64> = conn
                    .query_row(
                        "SELECT user_id FROM api_useroauth WHERE op = ?1 AND oauth_type = ?2 AND issuer = ?3 AND openid = ?4 LIMIT 1",
                        params![provider.op.as_str(), oauth_type.as_str(), issuer.as_str(), openid.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                if let Some(user_id) = linked {
                    let user = get_user(conn, user_id)
                        .ok_or_else(|| FlowError::Internal("linked user missing".to_string()))?;
                    if !user.is_active {
                        return Err(FlowError::Oidc("该账号已被禁用".to_string()));
                    }
                    touch_profile(conn, &user, claims)?;
                    return Ok(user);
                }
            }
            Err(FlowError::Internal(e.to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// OidcLogin 行与清理
// ---------------------------------------------------------------------------

struct LoginRow {
    id: i64,
    state: String,
    rid: String,
    uuid: String,
    api_domain: String,
    op: String,
    code_verifier: String,
    created_at: String,
    completed_at: Option<String>,
    access_token: String,
    user_id: Option<i64>,
    flow: String,
    initiator_ip: String,
}

fn load_login_by_state(conn: &Connection, state: &str) -> Option<LoginRow> {
    conn.query_row(
        "SELECT id, state, rid, uuid, api_domain, op, code_verifier, created_at, completed_at, access_token, user_id, flow, initiator_ip FROM api_oidclogin WHERE state = ?1 LIMIT 1",
        params![state],
        |r| {
            Ok(LoginRow {
                id: r.get(0)?,
                state: r.get(1)?,
                rid: r.get(2)?,
                uuid: r.get(3)?,
                api_domain: r.get(4)?,
                op: r.get(5)?,
                code_verifier: r.get(6)?,
                created_at: r.get(7)?,
                completed_at: r.get(8)?,
                access_token: r.get(9)?,
                user_id: r.get(10)?,
                flow: r.get(11)?,
                initiator_ip: r.get(12)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn delete_login(conn: &Connection, id: i64) {
    let _ = conn.execute("DELETE FROM api_oidclogin WHERE id = ?1", params![id]);
}

fn cleanup_expired(conn: &Connection) {
    let current = now();
    let pending_cutoff = fmt_dt(&(current - time::Duration::seconds(LOGIN_TTL_SECONDS * 2)));
    let completed_cutoff =
        fmt_dt(&(current - time::Duration::seconds(COMPLETED_LOGIN_TTL_SECONDS * 2)));
    let _ = conn.execute(
        "DELETE FROM api_oidclogin WHERE created_at < ?1",
        params![pending_cutoff],
    );
    let _ = conn.execute(
        "DELETE FROM api_oidclogin WHERE completed_at < ?1",
        params![completed_cutoff],
    );
}

/// 对应 manage.py cleanup_expired_logins：删除过期 OIDC 记录并返回删除条数。
pub fn run_cleanup(pool: &r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>) -> usize {
    let Ok(conn) = pool.get() else {
        return 0;
    };
    let current = now();
    let pending_cutoff = fmt_dt(&(current - time::Duration::seconds(LOGIN_TTL_SECONDS * 2)));
    let completed_cutoff =
        fmt_dt(&(current - time::Duration::seconds(COMPLETED_LOGIN_TTL_SECONDS * 2)));
    let pending = conn
        .execute(
            "DELETE FROM api_oidclogin WHERE created_at < ?1",
            params![pending_cutoff],
        )
        .unwrap_or(0);
    let completed = conn
        .execute(
            "DELETE FROM api_oidclogin WHERE completed_at < ?1",
            params![completed_cutoff],
        )
        .unwrap_or(0);
    pending + completed
}

// ---------------------------------------------------------------------------
// 响应与页面
// ---------------------------------------------------------------------------

fn err_json(msg: &str) -> Response {
    util::json_response(StatusCode::OK, json!({ "error": msg }))
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn render_page(title: &str, message: &str, status: u16) -> Response {
    let html = format!(
        concat!(
            "<!doctype html>\n<html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>{title}</title>\n",
            "<style>\n",
            "body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\n",
            "background:#0b1220;color:#e6edf7;font:16px/1.6 -apple-system,\"Segoe UI\",sans-serif}}\n",
            ".card{{max-width:420px;padding:32px 36px;border-radius:16px;background:#131c2e;\n",
            "box-shadow:0 18px 40px rgba(0,0,0,.35);text-align:center}}\n",
            "h1{{margin:0 0 12px;font-size:20px}}p{{margin:0;color:#9fb0c9}}\n",
            "</style></head><body><div class=\"card\"><h1>{title}</h1><p>{message}</p></div></body></html>"
        ),
        title = html_escape(title),
        message = html_escape(message),
    );
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    (
        code,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

fn add_cookie(mut resp: Response, cookie: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, value);
    }
    resp
}

fn redirect_to(location: &str, status: StatusCode) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => {
            let mut resp = Response::new(axum::body::Body::empty());
            *resp.status_mut() = status;
            resp.headers_mut().insert(header::LOCATION, value);
            // Django 的 HttpResponseRedirect 默认带 text/html; charset=utf-8 且正文为空，保持一致。
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp
        }
        Err(_) => render_page("登录失败", "登录地址非法。", 400),
    }
}

fn clear_cookie(name: &str) -> String {
    format!(
        "{}={{}}; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
        name
    )
    .replace("{}", "\"\"")
}

fn console_state_cookie(state: &AppState, value: &str, max_age: i64) -> String {
    let mut c = format!(
        "{}={}; Max-Age={}; HttpOnly; SameSite=Lax; Path=/",
        CONSOLE_STATE_COOKIE, value, max_age
    );
    if state.cfg.https {
        c.push_str("; Secure");
    }
    c
}

fn console_next_cookie(state: &AppState) -> String {
    let mut c = format!(
        "{}={}; Max-Age={}; HttpOnly; SameSite=Lax; Path=/",
        CONSOLE_NEXT_COOKIE, "/web/", LOGIN_TTL_SECONDS
    );
    if state.cfg.https {
        c.push_str("; Secure");
    }
    c
}

fn session_cookie_value(state: &AppState, session: &auth::Session) -> String {
    let mut c = format!(
        "sessionid={}; HttpOnly; Path=/; SameSite=Lax; Max-Age={}",
        session.key, state.cfg.session_cookie_age
    );
    if state.cfg.session_cookie_secure {
        c.push_str("; Secure");
    }
    c
}

fn csrf_cookie_value(state: &AppState, token: &str) -> String {
    let mut c = format!(
        "csrftoken={}; Path=/; SameSite=Lax; Max-Age=31449600",
        token
    );
    if state.cfg.csrf_cookie_secure {
        c.push_str("; Secure");
    }
    c
}

fn user_payload(user: &User) -> Value {
    let display_name = if user.display_name.is_empty() {
        user.username.clone()
    } else {
        user.display_name.clone()
    };
    json!({
        "name": user.username,
        "display_name": display_name,
        "avatar": user.avatar,
        "email": user.email,
        "note": user.note,
        "status": user.status.unwrap_or(1),
        "info": {},
        "is_admin": user.is_admin,
        "third_auth_type": "oidc",
    })
}

// ---------------------------------------------------------------------------
// 回调收尾
// ---------------------------------------------------------------------------

async fn fetch_callback_claims(
    state: &AppState,
    provider: &Provider,
    row: &LoginRow,
    code: &str,
) -> Result<Value, FlowError> {
    let callback = redirect_uri(state, &row.api_domain)?;
    fetch_claims(
        state,
        provider,
        code,
        &callback,
        &row.code_verifier,
        Some(&row.state),
    )
    .await
}

// ---------------------------------------------------------------------------
// 路由处理器
// ---------------------------------------------------------------------------

/// POST /api/oidc/auth -> {code, url}；code 供客户端轮询。
pub async fn oidc_auth(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    if ctx.method != Method::POST {
        return err_json("请求方式错误！");
    }
    if !state.cfg.oidc_client_flow {
        return err_json("客户端第三方登录未启用，请使用控制台登录或其他登录方式。");
    }
    let limit = state.cfg.oidc_max_per_hour;
    if throttle::too_many(&state, "oidc", &ctx.ip, limit, 3600, "") {
        return util::json_response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "请求过于频繁，请稍后再试。" }),
        );
    }
    throttle::hit(&state, "oidc", &ctx.ip, 3600, "");
    let Ok(conn) = state.pool.get() else {
        return util::json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "服务器内部错误" }),
        );
    };
    if load_providers(&conn, &state).is_empty() {
        return err_json("未配置 OIDC 登录");
    }
    let raw_body = String::from_utf8_lossy(&ctx.body).to_string();
    let text = if raw_body.is_empty() {
        "{}"
    } else {
        raw_body.as_str()
    };
    let data: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return err_json("请求体不是合法的 JSON"),
    };
    if !data.is_object() {
        return err_json("请求体必须是 JSON 对象");
    }
    let rid = json_truthy_string(data.get("id"))
        .trim()
        .chars()
        .take(100)
        .collect::<String>();
    if rid.is_empty() {
        return err_json("缺少设备 ID");
    }
    let op = json_truthy_string(data.get("op"))
        .trim()
        .chars()
        .take(64)
        .collect::<String>();
    let Some(provider) = provider_for(&conn, &state, &op) else {
        return err_json("登录方式不存在或已停用");
    };
    let api_domain = truncate_chars(&ctx.absolute_root(), 255);
    let (state_tok, verifier, url) = match begin_auth(&state, &provider, &api_domain).await {
        Ok(v) => v,
        Err(e) => return err_json(&e.0),
    };
    let uuid = json_truthy_string(data.get("uuid"))
        .chars()
        .take(100)
        .collect::<String>();
    let op_row = provider.op.chars().take(64).collect::<String>();
    let created = fmt_dt(&now());
    let inserted = conn.execute(
        "INSERT INTO api_oidclogin (state, rid, uuid, api_domain, op, code_verifier, created_at, access_token, flow, initiator_ip) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', 'client', ?8)",
        params![
            state_tok.chars().take(64).collect::<String>(),
            rid,
            uuid,
            api_domain,
            op_row,
            verifier.chars().take(128).collect::<String>(),
            created,
            ctx.ip.chars().take(64).collect::<String>(),
        ],
    );
    if inserted.is_err() {
        return util::json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "登录请求创建失败，请稍后重试。" }),
        );
    }
    cleanup_expired(&conn);
    util::json_ok(json!({ "code": state_tok, "url": url }))
}

/// GET /api/oidc/auth-query -> 未完成时返回客户端识别的固定错误。
pub async fn oidc_auth_query(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    if ctx.method != Method::GET {
        return err_json("请求方式错误！");
    }
    if !state.cfg.oidc_client_flow {
        return err_json(PENDING_ERROR);
    }
    let code = ctx.q("code");
    let rid = ctx.q("id");
    let Ok(conn) = state.pool.get() else {
        return err_json(PENDING_ERROR);
    };
    let row = if code.is_empty() {
        None
    } else {
        load_login_by_state(&conn, &code)
    };
    let Some(row) = row else {
        return err_json(PENDING_ERROR);
    };
    if row.flow != "client" || rid.is_empty() || row.rid != rid {
        return err_json(PENDING_ERROR);
    }
    if row.initiator_ip.is_empty() || row.initiator_ip != ctx.ip {
        // 轮询方必须与发起客户端同源，避免把登录链接转发给他人后取走令牌。
        delete_login(&conn, row.id);
        return err_json(PENDING_ERROR);
    }
    let current = now();
    let completed = match &row.completed_at {
        None => {
            if older_than(&current, &row.created_at, LOGIN_TTL_SECONDS) {
                delete_login(&conn, row.id);
            }
            return err_json(PENDING_ERROR);
        }
        Some(v) => v.clone(),
    };
    if row.access_token.is_empty() {
        if older_than(&current, &row.created_at, LOGIN_TTL_SECONDS) {
            delete_login(&conn, row.id);
        }
        return err_json(PENDING_ERROR);
    }
    if older_than(&current, &completed, COMPLETED_LOGIN_TTL_SECONDS) {
        delete_login(&conn, row.id);
        return err_json(PENDING_ERROR);
    }
    let access_token = match state.secrets.decrypt(&row.access_token) {
        Ok(v) => v,
        Err(_) => {
            delete_login(&conn, row.id);
            return err_json(PENDING_ERROR);
        }
    };
    let token_hash = crypto::hash_token(&access_token);
    let token_exp: Option<Option<String>> = conn
        .query_row(
            "SELECT expires_at FROM api_rustdesktoken WHERE token_hash = ?1 LIMIT 1",
            params![token_hash],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten();
    let user = row.user_id.and_then(|uid| get_user(&conn, uid));
    let token_ok = match (&token_exp, &user) {
        (Some(Some(exp_text)), Some(_)) => match parse_dt(exp_text) {
            Some(exp) => exp > current,
            None => false,
        },
        _ => false,
    };
    if !token_ok {
        delete_login(&conn, row.id);
        return err_json(PENDING_ERROR);
    }
    let user = user.unwrap_or_else(|| unreachable!());
    let body = json!({
        "access_token": access_token,
        "type": "access_token",
        "tfa_type": "",
        "secret": "",
        "user": user_payload(&user),
    });
    delete_login(&conn, row.id);
    util::json_ok(body)
}

/// GET /api/oidc/console/auth?op=xxx：控制台登录页的第三方登录入口。
pub async fn console_oauth_start(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    if ctx.method != Method::GET {
        return render_page("登录失败", "不支持的请求方式。", 405);
    }
    let limit = state.cfg.oidc_max_per_hour;
    if throttle::too_many(&state, "oidc", &ctx.ip, limit, 3600, "") {
        return render_page("登录失败", "请求过于频繁，请稍后再试。", 429);
    }
    throttle::hit(&state, "oidc", &ctx.ip, 3600, "");
    let op = ctx.q("op").trim().chars().take(64).collect::<String>();
    let Ok(conn) = state.pool.get() else {
        return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
    };
    let Some(provider) = provider_for(&conn, &state, &op) else {
        return render_page("登录失败", "登录方式不存在或已停用。", 400);
    };
    let api_domain = truncate_chars(&ctx.absolute_root(), 255);
    let (state_tok, verifier, url) = match begin_auth(&state, &provider, &api_domain).await {
        Ok(v) => v,
        Err(e) => return render_page("登录失败", &e.0, 400),
    };
    let created = fmt_dt(&now());
    let inserted = conn.execute(
        "INSERT INTO api_oidclogin (state, rid, uuid, api_domain, op, code_verifier, created_at, access_token, flow, initiator_ip) VALUES (?1, '', '', ?2, ?3, ?4, ?5, '', 'console', ?6)",
        params![
            state_tok.chars().take(64).collect::<String>(),
            api_domain,
            provider.op.chars().take(64).collect::<String>(),
            verifier.chars().take(128).collect::<String>(),
            created,
            ctx.ip.chars().take(64).collect::<String>(),
        ],
    );
    if inserted.is_err() {
        return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
    }
    cleanup_expired(&conn);
    let mut resp = redirect_to(&url, StatusCode::FOUND);
    resp = add_cookie(
        resp,
        &console_state_cookie(&state, &state_tok, LOGIN_TTL_SECONDS),
    );
    if ctx.q("next") == "/web/" {
        resp = add_cookie(resp, &console_next_cookie(&state));
    } else {
        resp = add_cookie(resp, &clear_cookie(CONSOLE_NEXT_COOKIE));
    }
    resp
}

/// GET /api/oidc/callback：IdP 回调，换取 token、建立账号。
pub async fn oidc_callback(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    if ctx.method != Method::GET {
        return render_page("登录失败", "不支持的请求方式。", 405);
    }
    let state_param = ctx.q("state");
    let code = ctx.q("code");
    let Ok(conn) = state.pool.get() else {
        return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
    };
    let row = if state_param.is_empty() {
        None
    } else {
        load_login_by_state(&conn, &state_param)
    };
    let Some(row) = row else {
        return render_page("登录失败", "登录请求不存在或已过期，请重新发起登录。", 400);
    };
    if row.state != state_param {
        return render_page("登录失败", "登录请求不存在或已过期，请重新发起登录。", 400);
    }
    let current = now();
    if older_than(&current, &row.created_at, LOGIN_TTL_SECONDS) {
        delete_login(&conn, row.id);
        return render_page("登录失败", "登录请求已过期，请重新发起登录。", 400);
    }
    let error_param = ctx.q("error");
    if !error_param.is_empty() {
        let description = ctx.q("error_description");
        // 只展示标准 error 码，description 可能被上游塞入任意文案，只记录在服务端日志。
        eprintln!(
            "OIDC provider error {}: {}",
            error_param,
            description.chars().take(300).collect::<String>()
        );
        delete_login(&conn, row.id);
        return render_page(
            "登录失败",
            &format!("身份提供方返回了错误：{}", error_param),
            400,
        );
    }
    if code.is_empty() {
        return render_page("登录失败", "缺少授权码，请重新发起登录。", 400);
    }
    let Some(provider) = provider_for(&conn, &state, &row.op) else {
        delete_login(&conn, row.id);
        return render_page(
            "登录失败",
            "该登录方式已被删除或停用，请重新发起登录。",
            400,
        );
    };
    let is_console = row.flow == "console";
    if !is_console && !state.cfg.oidc_client_flow {
        delete_login(&conn, row.id);
        return render_page(
            "登录失败",
            "客户端第三方登录未启用，请使用控制台登录或其他登录方式。",
            403,
        );
    }
    if !is_console && (row.initiator_ip.is_empty() || row.initiator_ip != ctx.ip) {
        delete_login(&conn, row.id);
        return render_page(
            "登录失败",
            "登录请求与发起端不一致，请在同一设备上重新发起登录。",
            400,
        );
    }
    let jar = auth::cookies(&ctx.headers);
    let cookie_state = jar.get(CONSOLE_STATE_COOKIE).cloned().unwrap_or_default();
    if is_console && cookie_state != state_param {
        delete_login(&conn, row.id);
        return render_page(
            "登录失败",
            "登录请求与当前浏览器不匹配，请重新发起登录。",
            400,
        );
    }
    // 回调可能被并发或重放：先原子抢占，失败的一方只返回错误，不能删除另一方的结果。
    let claimed_at = fmt_dt(&now());
    let claimed = conn.execute(
        "UPDATE api_oidclogin SET claimed_at = ?1 WHERE id = ?2 AND claimed_at IS NULL AND completed_at IS NULL",
        params![claimed_at, row.id],
    );
    if claimed.unwrap_or(0) == 0 {
        return render_page(
            "登录失败",
            "登录请求正在处理或已完成，请重新发起登录。",
            400,
        );
    }
    let claims = match fetch_callback_claims(&state, &provider, &row, &code).await {
        Ok(c) => c,
        Err(FlowError::Oidc(msg)) => {
            delete_login(&conn, row.id);
            return render_page("登录失败", &msg, 400);
        }
        Err(FlowError::Internal(msg)) => {
            eprintln!("OIDC callback failed: {}", msg);
            delete_login(&conn, row.id);
            return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
        }
    };
    if is_console {
        let user = match resolve_user(&conn, &state, &provider, &claims) {
            Ok(u) => u,
            Err(FlowError::Oidc(msg)) => {
                delete_login(&conn, row.id);
                return render_page("登录失败", &msg, 400);
            }
            Err(FlowError::Internal(msg)) => {
                eprintln!("OIDC callback failed: {}", msg);
                delete_login(&conn, row.id);
                return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
            }
        };
        // 控制台流程：建立浏览器会话后回控制台（或白名单 /web/）；OidcLogin 行用完即删。
        delete_login(&conn, row.id);
        let next = jar
            .get(CONSOLE_NEXT_COOKIE)
            .map(|s| s.as_str())
            .unwrap_or("");
        let target = if next == "/web/" {
            "/web/"
        } else {
            "/console/"
        };
        let session = match auth::create_session(&conn, user.id, state.cfg.session_cookie_age) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("OIDC session create failed: {}", e);
                return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
            }
        };
        let _ = conn.execute(
            "UPDATE api_userprofile SET last_login = ?1 WHERE id = ?2",
            params![fmt_dt(&now()), user.id],
        );
        let mut resp = redirect_to(target, StatusCode::FOUND);
        resp = add_cookie(resp, &session_cookie_value(&state, &session));
        resp = add_cookie(resp, &csrf_cookie_value(&state, &session.csrf_token));
        resp = add_cookie(resp, &clear_cookie(CONSOLE_STATE_COOKIE));
        resp = add_cookie(resp, &clear_cookie(CONSOLE_NEXT_COOKIE));
        return resp;
    }
    let user = match resolve_user(&conn, &state, &provider, &claims) {
        Ok(u) => u,
        Err(FlowError::Oidc(msg)) => {
            delete_login(&conn, row.id);
            return render_page("登录失败", &msg, 400);
        }
        Err(FlowError::Internal(msg)) => {
            eprintln!("OIDC callback failed: {}", msg);
            delete_login(&conn, row.id);
            return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
        }
    };
    let token = match auth::issue_token(
        &conn,
        &user,
        &row.rid,
        &row.uuid,
        state.cfg.token_ttl_seconds,
        None,
        None,
    ) {
        Ok((t, _)) => t,
        Err(e) => {
            eprintln!("OIDC token issue failed: {}", e);
            delete_login(&conn, row.id);
            return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
        }
    };
    let encrypted = match state.secrets.encrypt(&token) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("OIDC token encrypt failed: {}", e);
            delete_login(&conn, row.id);
            return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
        }
    };
    let updated = conn.execute(
        "UPDATE api_oidclogin SET completed_at = ?1, access_token = ?2, user_id = ?3 WHERE id = ?4",
        params![fmt_dt(&now()), encrypted, user.id, row.id],
    );
    if updated.is_err() {
        delete_login(&conn, row.id);
        return render_page("登录失败", "无法完成登录，请重试或联系管理员。", 400);
    }
    render_page("登录成功", "已完成认证，请返回 RustDesk 客户端。", 200)
}

// ---------------------------------------------------------------------------
// 路由挂载
// ---------------------------------------------------------------------------

pub fn mount(r: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    r.route("/api/oidc/auth-query", any(oidc_auth_query))
        .route("/api/oidc/auth-query/", any(oidc_auth_query))
        .route("/api/oidc/console/auth", any(console_oauth_start))
        .route("/api/oidc/console/auth/", any(console_oauth_start))
        .route("/api/oidc/auth", any(oidc_auth))
        .route("/api/oidc/auth/", any(oidc_auth))
        .route("/api/oidc/callback", any(oidc_callback))
        .route("/api/oidc/callback/", any(oidc_callback))
}
