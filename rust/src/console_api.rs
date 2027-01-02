//! 控制台 API（对应 api/console_api.py）。
//!
//! 挂载点：/api/console/*，以及 /console/ 控制台入口。
//! 认证：控制台 Session（rustdesk_session）+ CSRF 双提交校验；
//! 权限：is_admin 看全部；普通用户只看自己名下的设备、自己的地址簿与共享地址簿。

use crate::auth::{self, Session};
use crate::config::{Config, APP_VERSION};
use crate::crypto;
use crate::models::{self, Device, User};
use crate::req::{into_ctx, page_params, pystr, Ctx};
use crate::services::{self, Ab};
use crate::state::AppState;
use crate::tag_colors::normalize_color;
use crate::throttle;
use crate::util::{self, fmt_dt, now, truncate_chars, LocalDateTime};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::Response;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use time::Duration;

// ---------------------------------------------------------------------------
// 响应与通用小工具
// ---------------------------------------------------------------------------

fn fail(msg: &str, status: StatusCode, field: Option<&str>) -> Response {
    let mut payload = Map::new();
    payload.insert("ok".to_string(), Value::Bool(false));
    payload.insert("msg".to_string(), Value::String(msg.to_string()));
    if let Some(f) = field {
        if !f.is_empty() {
            payload.insert("field".to_string(), Value::String(f.to_string()));
        }
    }
    util::json_response(status, Value::Object(payload))
}

fn bad(msg: &str) -> Response {
    fail(msg, StatusCode::BAD_REQUEST, None)
}

fn bad_field(msg: &str, field: &str) -> Response {
    fail(msg, StatusCode::BAD_REQUEST, Some(field))
}

/// save_oauth_providers 的 Err 默认按 400 回给用户；内部故障（加密失败等）用这个前缀区分，
/// 交给调用方转成 500。
const INTERNAL_ERROR_PREFIX: &str = "\u{1}internal:";

fn server_error() -> Response {
    fail("服务暂不可用", StatusCode::INTERNAL_SERVER_ERROR, None)
}

/// 写路径上的 SQL 失败不再静默忽略：与原 Python 版一致，数据库故障返回 500。
macro_rules! must {
    ($e:expr) => {
        if ($e).is_err() {
            return server_error();
        }
    };
}

fn ok_only() -> Response {
    util::json_ok(json!({ "ok": true }))
}

fn status_code(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST)
}

fn add_cookie(mut resp: Response, cookie: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// Python 真值判断。
fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// (data.get(key) or "") 的字符串形态（用于写入 CharField 类字段）。
fn or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) => {
            if a.is_empty() {
                String::new()
            } else {
                Value::Array(a.clone()).to_string()
            }
        }
        Some(Value::Object(o)) => {
            if o.is_empty() {
                String::new()
            } else {
                Value::Object(o.clone()).to_string()
            }
        }
    }
}

/// (data.get(key) or "") 且要求结果为 str：非字符串的真值返回 Err。
fn or_empty_strict(v: Option<&Value>) -> Result<String, ()> {
    match v {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) if !py_truthy(Some(v)) => Ok(String::new()),
        Some(_) => Err(()),
    }
}

fn bool_field(obj: &Value, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(v) => py_truthy(Some(v)),
        None => default,
    }
}

/// Python int(x) 的近似：失败返回 None。
fn py_int_strict(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => {
            crate::req::py_int(s).map(|x| x.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
        }
        _ => None,
    }
}

/// 转义 `\ % _` 后生成可直接绑定到 `LIKE ?n ESCAPE '\'` 的模式串。
/// NUL 截断交给 SQLite 自己处理（Django 也是把原文交给数据库）。
fn like_sql(raw: &str) -> Option<String> {
    let kw = raw.trim();
    if kw.is_empty() {
        return None;
    }
    let mut escaped = String::new();
    for ch in kw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '%' => escaped.push_str("\\%"),
            '_' => escaped.push_str("\\_"),
            c => escaped.push(c),
        }
    }
    Some(format!("%{escaped}%"))
}

fn fmt_time(v: Option<&str>) -> String {
    match v {
        None => String::new(),
        Some("") => String::new(),
        Some(s) => match util::parse_dt(s) {
            Some(dt) => util::fmt_dt_seconds(&dt),
            None => s.to_string(),
        },
    }
}

fn is_online(update_time: Option<&str>, online_secs: i64) -> bool {
    let Some(s) = update_time else { return false };
    let Some(dt) = util::parse_dt(s) else {
        return false;
    };
    now() - dt <= Duration::seconds(online_secs)
}

fn parse_query_date(text: &str, end_of_day: bool) -> Option<LocalDateTime> {
    if text.is_empty() {
        return None;
    }
    if let Some(dt) = util::parse_dt(text) {
        return Some(dt);
    }
    if let Ok(d) = time::Date::parse(
        text,
        time::macros::format_description!("[year]-[month]-[day]"),
    ) {
        let t = if end_of_day {
            time::Time::from_hms(23, 59, 59).ok()?
        } else {
            time::Time::from_hms(0, 0, 0).ok()?
        };
        return Some(LocalDateTime::new(d, t));
    }
    None
}

/// 与 Django 在 SQLite 上绑定的时间参数格式一致：微秒为 0 时省略小数部分，否则 6 位。
fn dt_param(dt: &LocalDateTime) -> String {
    util::fmt_dt(dt)
}

fn duration_text(start: Option<&str>, end: Option<&str>) -> String {
    let (Some(s), Some(e)) = (start, end) else {
        return String::new();
    };
    if s.is_empty() || e.is_empty() {
        return String::new();
    }
    let (Some(sd), Some(ed)) = (util::parse_dt(s), util::parse_dt(e)) else {
        return String::new();
    };
    let total = (ed - sd).whole_seconds();
    let h = total.div_euclid(3600);
    let m = total.rem_euclid(3600) / 60;
    let sec = total.rem_euclid(60);
    format!("{:02}:{:02}:{:02}", h, m, sec)
}

fn uid_unset(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 运行时系统设置（对应 api/settings_store.py）
// ---------------------------------------------------------------------------

const SETTINGS_CACHE_PREFIX: &str = "syssetting:";
const SENSITIVE_KEYS: [&str; 1] = ["oidc_client_secret"];

fn decode_setting(state: &AppState, key: &str, value: String) -> Option<String> {
    if SENSITIVE_KEYS.contains(&key) && !value.is_empty() {
        // 运行密钥更换后旧密文不可用：按未配置处理
        state.secrets.decrypt(&value).ok()
    } else {
        Some(value)
    }
}

/// 读取系统设置；数据库不可用时返回 None。
pub fn get_setting(conn: &Connection, state: &AppState, key: &str) -> Option<String> {
    let cache_key = format!("{}{}", SETTINGS_CACHE_PREFIX, key);
    if let Some(cached) = state.cache_get_text(&cache_key) {
        return decode_setting(state, key, cached);
    }
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM api_systemsetting WHERE key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten();
    let value = value?;
    state.cache_set_text(&cache_key, &value, 300);
    decode_setting(state, key, value)
}

/// 写入系统设置（敏感键加密存储），并清除缓存。
pub fn set_setting(
    conn: &Connection,
    state: &AppState,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let stored = if SENSITIVE_KEYS.contains(&key) {
        // 加密失败不能降级成明文落库（Python 侧 SecretStoreError → 500）。
        state.secrets.encrypt(value)?
    } else {
        value.to_string()
    };
    let t = fmt_dt(&now());
    let updated = conn
        .execute(
            "UPDATE api_systemsetting SET value = ?1, updated_at = ?2 WHERE key = ?3",
            params![stored, t, key],
        )
        .unwrap_or(0);
    if updated == 0 {
        conn.execute(
            "INSERT INTO api_systemsetting (key, updated_at, value) VALUES (?1, ?2, ?3)",
            params![key, t, stored],
        )
        .map_err(|e| e.to_string())?;
    }
    state.cache_delete(&format!("{}{}", SETTINGS_CACHE_PREFIX, key));
    Ok(())
}

pub fn bool_setting(conn: &Connection, state: &AppState, key: &str, default: bool) -> bool {
    match get_setting(conn, state, key) {
        None => default,
        Some(raw) => matches!(
            raw.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
    }
}

/// 是否允许用户自助注册（默认取环境变量 ALLOW_REGISTRATION）。
pub fn allow_registration(conn: &Connection, state: &AppState) -> bool {
    bool_setting(
        conn,
        state,
        "allow_registration",
        state.cfg.allow_registration,
    )
}

// ---------------------------------------------------------------------------
// 密码强度校验（对应 原 Python 版 AUTH_PASSWORD_VALIDATORS，zh-hans 文案）
// ---------------------------------------------------------------------------

static PASSWORD_VALIDATION: OnceLock<bool> = OnceLock::new();

fn password_validation_enabled() -> bool {
    *PASSWORD_VALIDATION.get_or_init(|| match Config::load() {
        Ok(c) => c.password_validation,
        Err(_) => match std::env::var("PASSWORD_VALIDATION") {
            Ok(v) => !matches!(
                v.trim().to_lowercase().as_str(),
                "0" | "false" | "no" | "n" | "off" | ""
            ),
            Err(_) => true,
        },
    })
}

/// 常见密码表（沿用原 Python 版内置表，文件 common_passwords.txt）。
static COMMON_PASSWORDS: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();

fn common_passwords() -> &'static std::collections::HashSet<&'static str> {
    COMMON_PASSWORDS.get_or_init(|| {
        include_str!("../common_passwords.txt")
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect()
    })
}

/// SequenceMatcher.quick_ratio 的字符多重集匹配数。
fn multiset_matches(a: &str, b: &str) -> usize {
    let mut counts: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for c in b.chars() {
        *counts.entry(c).or_insert(0) += 1;
    }
    let mut matched = 0usize;
    for c in a.chars() {
        if let Some(n) = counts.get_mut(&c) {
            if *n > 0 {
                *n -= 1;
                matched += 1;
            }
        }
    }
    matched
}

/// 原 Python 版 UserAttributeSimilarityValidator：quick_ratio >= 0.7 视为过于相似。
fn too_similar(password: &str, value: &str) -> bool {
    let pw = password.to_lowercase();
    let val = value.to_lowercase();
    if val.is_empty() {
        return false;
    }
    let mut parts: Vec<String> = vec![val.clone()];
    for part in val.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        parts.push(part.to_string());
    }
    let total = pw.chars().count();
    for part in parts {
        let part = part.trim().to_string();
        if part.is_empty() {
            continue;
        }
        let plen = part.chars().count();
        if total + plen == 0 {
            continue;
        }
        let ratio = 2.0 * multiset_matches(&pw, &part) as f64 / (total + plen) as f64;
        if ratio >= 0.7 {
            return true;
        }
    }
    false
}

/// 返回密码强度问题；通过返回 None。PASSWORD_VALIDATION=0 时关闭。
pub fn password_problem(password: &str, user: Option<&User>) -> Option<String> {
    if !password_validation_enabled() {
        return None;
    }
    let mut messages: Vec<String> = Vec::new();
    if let Some(u) = user {
        if too_similar(password, &u.username) {
            messages.push("密码跟 用户名 太相似了。".to_string());
        }
        if !u.email.is_empty() && too_similar(password, &u.email) {
            messages.push("密码跟 邮箱 太相似了。".to_string());
        }
    }
    if password.chars().count() < 8 {
        messages.push("此密码太短，至少要包含 8 个字符。".to_string());
    }
    if common_passwords().contains(password.to_lowercase().trim()) {
        messages.push("这个密码太常见了。".to_string());
    }
    if !password.is_empty() && password.chars().all(|c| c.is_numeric()) {
        messages.push("密码只包含数字。".to_string());
    }
    if messages.is_empty() {
        None
    } else {
        Some(messages.join(" "))
    }
}

// ---------------------------------------------------------------------------
// OIDC / 第三方登录配置
// ---------------------------------------------------------------------------

const GOOGLE_ISSUER: &str = "https://accounts.google.com";

#[derive(Clone)]
struct OauthProviderRow {
    id: i64,
    op: String,
    name: String,
    oauth_type: String,
    client_id: String,
    issuer: String,
    scopes: String,
    auto_register: bool,
    pkce_enable: bool,
    sort: i64,
    enabled: bool,
    client_secret: String,
}

fn load_oauth_providers(conn: &Connection) -> Vec<OauthProviderRow> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, op, name, oauth_type, client_id, issuer, scopes, auto_register, pkce_enable, sort, enabled, client_secret FROM api_oauthprovider ORDER BY sort, id",
    ) else {
        return out;
    };
    let rows = stmt.query_map([], |r| {
        Ok(OauthProviderRow {
            id: r.get(0)?,
            op: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            oauth_type: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            client_id: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            issuer: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            scopes: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            auto_register: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
            pkce_enable: r.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
            sort: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            enabled: r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            client_secret: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
        })
    });
    if let Ok(iter) = rows {
        out.extend(iter.filter_map(|r| r.ok()));
    }
    out
}

fn decrypted_secret(state: &AppState, stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    match state.secrets.decrypt(stored) {
        Ok(v) => v.trim().to_string(),
        Err(_) => String::new(),
    }
}

fn provider_identity(oauth_type: &str, issuer: &str) -> (String, String) {
    let t = oauth_type.trim().to_lowercase();
    let mut i = issuer.trim().trim_end_matches('/').to_string();
    if i.is_empty() && t == "google" {
        i = GOOGLE_ISSUER.to_string();
    }
    (truncate_chars(&t, 16), truncate_chars(&i, 255))
}

/// 只允许 HTTPS 绝对地址；调试模式额外允许本机 HTTP（近似 api/oidc.py::_validate_url）。
fn validate_oidc_url(url: &str, debug: bool) -> Result<(), String> {
    let lower = url.to_lowercase();
    let scheme = if lower.starts_with("https://") {
        "https"
    } else if lower.starts_with("http://") {
        "http"
    } else {
        return Err("OIDC 地址必须使用 HTTPS".to_string());
    };
    let rest = if scheme == "https" {
        &url[8..]
    } else {
        &url[7..]
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("OIDC 地址不能包含用户名或密码".to_string());
    }
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let host = host.trim();
    if host.is_empty() {
        return Err("OIDC 地址缺少主机名".to_string());
    }
    if scheme == "http" {
        let loopback = host == "localhost" || host == "127.0.0.1" || host == "::1";
        if !(debug && loopback) {
            return Err("OIDC 地址必须使用 HTTPS".to_string());
        }
    }
    Ok(())
}

fn oauth_public_provider(row: &OauthProviderRow, state: &AppState) -> Value {
    let has_secret = !decrypted_secret(state, &row.client_secret).is_empty();
    json!({
        "op": row.op,
        "name": row.name,
        "type": row.oauth_type,
        "issuer": row.issuer,
        "client_id": row.client_id,
        "scopes": row.scopes,
        "auto_register": row.auto_register,
        "pkce_enable": row.pkce_enable,
        "enabled": row.enabled,
        "sort": row.sort,
        "has_secret": has_secret,
    })
}

fn public_callback_url(state: &AppState, ctx: &Ctx) -> String {
    let configured = state.cfg.oidc_redirect_uri.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    if state.cfg.https || state.cfg.behind_proxy {
        let host = ctx.host.split(':').next().unwrap_or("").to_string();
        return format!("https://{}/api/oidc/callback", host);
    }
    format!("{}api/oidc/callback", ctx.absolute_root())
}

fn oidc_settings_payload(state: &AppState, conn: &Connection, ctx: &Ctx) -> Value {
    let rows = load_oauth_providers(conn);
    let mut providers: Vec<Value> = Vec::new();
    let mut any_enabled = false;
    for row in &rows {
        if row.enabled {
            any_enabled = true;
        }
        providers.push(oauth_public_provider(row, state));
    }
    json!({
        "enabled": any_enabled,
        "providers": providers,
        "redirect_uri": public_callback_url(state, ctx),
    })
}

fn is_valid_op(op: &str) -> bool {
    let len = op.chars().count();
    (1..=32).contains(&len)
        && op
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

struct NormalizedProvider {
    op: String,
    oauth_type: String,
    issuer: String,
    client_id: String,
    name: String,
    scopes: String,
    auto_register: bool,
    pkce_enable: bool,
    enabled: bool,
    sort: i64,
    secret: String,
    clear_secret: bool,
}

/// 按提交的列表整体同步登录方式；返回错误文案，成功返回 Ok。
fn save_oauth_providers(
    conn: &Connection,
    state: &AppState,
    items: Option<&Value>,
) -> Result<(), String> {
    let Some(Value::Array(items)) = items else {
        return Err("oidc.providers 必须是数组".to_string());
    };
    let mut normalized: Vec<NormalizedProvider> = Vec::new();
    let mut seen_ops: HashSet<String> = HashSet::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err("每个登录方式必须是对象".to_string());
        };
        let op = truncate_chars(or_empty(obj.get("op")).trim(), 32);
        if op.is_empty() {
            return Err("登录方式缺少 op".to_string());
        }
        if !is_valid_op(&op) {
            return Err(format!(
                "登录方式 op 只能包含字母、数字、下划线和短横线：{}",
                op
            ));
        }
        if !seen_ops.insert(op.clone()) {
            return Err(format!("登录方式 op 重复：{}", op));
        }
        let raw_type = or_empty(obj.get("type"));
        let oauth_type = if raw_type.trim().is_empty() {
            "oidc".to_string()
        } else {
            raw_type.trim().to_lowercase()
        };
        if !matches!(oauth_type.as_str(), "github" | "google" | "oidc") {
            return Err(format!("不支持的登录类型：{}", oauth_type));
        }
        let issuer = truncate_chars(
            or_empty(obj.get("issuer")).trim().trim_end_matches('/'),
            255,
        );
        if !issuer.is_empty() {
            if let Err(e) = validate_oidc_url(&issuer, state.cfg.debug) {
                return Err(format!("{} 的 issuer 非法：{}", op, e));
            }
        }
        if (oauth_type == "oidc" || oauth_type == "google") && issuer.is_empty() {
            return Err(format!("{} 缺少 issuer", op));
        }
        let client_id = truncate_chars(or_empty(obj.get("client_id")).trim(), 255);
        if client_id.is_empty() {
            return Err(format!("{} 缺少 client_id", op));
        }
        let sort = match obj.get("sort") {
            Some(v) if py_truthy(Some(v)) => py_int_strict(v).unwrap_or(0),
            _ => 0,
        };
        normalized.push(NormalizedProvider {
            op,
            oauth_type,
            issuer,
            client_id,
            name: truncate_chars(or_empty(obj.get("name")).trim(), 64),
            scopes: truncate_chars(or_empty(obj.get("scopes")).trim(), 255),
            auto_register: bool_field(item, "auto_register", true),
            pkce_enable: bool_field(item, "pkce_enable", true),
            enabled: bool_field(item, "enabled", true),
            sort,
            secret: truncate_chars(or_empty(obj.get("client_secret")).trim(), 255),
            clear_secret: py_truthy(obj.get("clear_secret")),
        });
    }
    let mut existing_map: HashMap<String, OauthProviderRow> = HashMap::new();
    for row in load_oauth_providers(conn) {
        existing_map.insert(row.op.clone(), row);
    }
    for item in &normalized {
        if item.secret.is_empty() && !item.clear_secret {
            let current_ready = existing_map
                .get(&item.op)
                .map(|row| !decrypted_secret(state, &row.client_secret).is_empty())
                .unwrap_or(false);
            if !current_ready {
                return Err(format!("{} 缺少 client_secret", item.op));
            }
        }
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let now_t = fmt_dt(&now());
    for item in &normalized {
        let old = existing_map.remove(&item.op);
        let old_identity = old
            .as_ref()
            .map(|r| provider_identity(&r.oauth_type, &r.issuer));
        let old_secret = old
            .as_ref()
            .map(|r| r.client_secret.clone())
            .unwrap_or_default();
        let secret_stored = if !item.secret.is_empty() {
            state
                .secrets
                .encrypt(&item.secret)
                .map_err(|e| format!("{}{}", INTERNAL_ERROR_PREFIX, e))?
        } else if item.clear_secret {
            String::new()
        } else {
            old_secret
        };
        match old {
            Some(row) => {
                tx.execute(
                    "UPDATE api_oauthprovider SET oauth_type=?1, issuer=?2, client_id=?3, name=?4, scopes=?5, auto_register=?6, pkce_enable=?7, enabled=?8, sort=?9, client_secret=?10, updated_at=?11 WHERE id=?12",
                    params![
                        item.oauth_type,
                        item.issuer,
                        item.client_id,
                        item.name,
                        item.scopes,
                        item.auto_register as i64,
                        item.pkce_enable as i64,
                        item.enabled as i64,
                        item.sort,
                        secret_stored,
                        now_t,
                        row.id
                    ],
                )
                .map_err(|e| e.to_string())?;
                let new_identity = provider_identity(&item.oauth_type, &item.issuer);
                if let Some(old_id) = old_identity {
                    if old_id != new_identity {
                        let _ =
                            tx.execute("DELETE FROM api_useroauth WHERE op = ?1", params![item.op]);
                    }
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO api_oauthprovider (op, name, oauth_type, client_id, issuer, scopes, auto_register, pkce_enable, sort, enabled, updated_at, client_secret) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![
                        item.op,
                        item.name,
                        item.oauth_type,
                        item.client_id,
                        item.issuer,
                        item.scopes,
                        item.auto_register as i64,
                        item.pkce_enable as i64,
                        item.sort,
                        item.enabled as i64,
                        now_t,
                        secret_stored
                    ],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    for row in existing_map.values() {
        tx.execute("DELETE FROM api_useroauth WHERE op = ?1", params![row.op])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM api_oauthprovider WHERE id = ?1",
            params![row.id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 会话 / CSRF / 登录态
// ---------------------------------------------------------------------------

fn csrf_guard(state: &AppState, ctx: &Ctx) -> Result<Option<Session>, Response> {
    let session = auth::session_from_headers(state, &ctx.headers);
    if !auth::csrf_valid(&ctx.method, &ctx.headers, session.as_ref()) {
        return Err(fail("CSRF 校验失败", StatusCode::FORBIDDEN, None));
    }
    Ok(session)
}

fn login_guard(
    conn: &Connection,
    _ctx: &Ctx,
    session: Option<Session>,
) -> Result<(Session, User), Response> {
    // csrf_guard 已经按同一组 Cookie 查过会话；None 即没有有效会话，不再重复查库。
    let Some(session) = session else {
        return Err(fail("未登录", StatusCode::UNAUTHORIZED, None));
    };
    let Some(user) = models::get_user(conn, session.user_id) else {
        return Err(fail("未登录", StatusCode::UNAUTHORIZED, None));
    };
    if !user.is_active {
        // 原 Python 版 ModelBackend 对 is_active=False 返回匿名用户 → 401 未登录（不是 403）。
        return Err(fail("未登录", StatusCode::UNAUTHORIZED, None));
    }
    if session.auth_hash != auth::password_fingerprint(&user.password) {
        return Err(fail("未登录", StatusCode::UNAUTHORIZED, None));
    }
    Ok((session, user))
}

fn admin_guard(
    conn: &Connection,
    ctx: &Ctx,
    session: Option<Session>,
) -> Result<(Session, User), Response> {
    let pair = login_guard(conn, ctx, session)?;
    if !pair.1.is_admin {
        return Err(fail("无权限", StatusCode::FORBIDDEN, None));
    }
    Ok(pair)
}

fn session_cookie_value(state: &AppState, session: &Session) -> String {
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

fn attach_session(resp: Response, state: &AppState, session: &Session) -> Response {
    let resp = add_cookie(resp, &session_cookie_value(state, session));
    add_cookie(resp, &csrf_cookie_value(state, &session.csrf_token))
}

/// 对应 原 Python 版 ensure_csrf_cookie：安全方法响应时若缺少/不匹配 csrftoken Cookie 则补发。
fn attach_csrf(resp: Response, state: &AppState, ctx: &Ctx, session: Option<&Session>) -> Response {
    if ctx.method != Method::GET && ctx.method != Method::HEAD {
        return resp;
    }
    let jar = auth::cookies(&ctx.headers);
    let existing = jar.get("csrftoken").cloned().unwrap_or_default();
    let session = session.cloned();
    match &session {
        Some(s) if existing == s.csrf_token && !existing.is_empty() => return resp,
        None if !existing.is_empty() => return resp,
        _ => {}
    }
    let token = match session {
        Some(s) => s.csrf_token,
        None => crypto::generate_token(),
    };
    add_cookie(resp, &csrf_cookie_value(state, &token))
}

fn create_console_session(state: &AppState, conn: &Connection, user_id: i64) -> Option<Session> {
    auth::create_session(conn, user_id, state.cfg.session_cookie_age).ok()
}

fn web_token_rid(session_key: &str) -> String {
    format!("w{}", &crypto::sha256_hex(session_key.as_bytes())[..15])
}

pub(crate) fn dummy_user(username: &str) -> User {
    User {
        id: 0,
        password: String::new(),
        last_login: None,
        is_superuser: false,
        username: username.to_string(),
        rid: String::new(),
        uuid: String::new(),
        auto_login: false,
        rtype: String::new(),
        device_info: String::new(),
        is_active: true,
        is_admin: false,
        avatar: String::new(),
        display_name: String::new(),
        email: String::new(),
        note: String::new(),
        status: Some(1),
        verifier: String::new(),
    }
}

// ---------------------------------------------------------------------------
// 序列化与查询辅助
// ---------------------------------------------------------------------------

/// 列表接口预计算的关联数据，避免逐行查询（N+1）。
#[derive(Default)]
struct JsonCache {
    usernames: HashMap<i64, String>,
    ab_peer_counts: HashMap<i64, i64>,
    group_member_counts: HashMap<i64, i64>,
    user_peer_counts: HashMap<String, i64>,
}

fn id_count_map(conn: &Connection, sql: &str) -> HashMap<i64, i64> {
    let mut out = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
            out.extend(rows.filter_map(|r| r.ok()));
        }
    }
    out
}

impl JsonCache {
    fn load(conn: &Connection) -> Self {
        let mut usernames = HashMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT id, username FROM api_userprofile") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            {
                usernames.extend(rows.filter_map(|r| r.ok()));
            }
        }
        let mut user_peer_counts = HashMap::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT uid, COUNT(*) FROM api_rustdeskpeer GROUP BY uid")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
            }) {
                for (uid, n) in rows.filter_map(|r| r.ok()) {
                    if let Some(uid) = uid {
                        user_peer_counts.insert(uid, n);
                    }
                }
            }
        }
        Self {
            usernames,
            ab_peer_counts: id_count_map(
                conn,
                "SELECT ab_id, COUNT(*) FROM api_addressbookpeer GROUP BY ab_id",
            ),
            group_member_counts: id_count_map(
                conn,
                "SELECT group_id, COUNT(*) FROM api_devicegrouppeer GROUP BY group_id",
            ),
            user_peer_counts,
        }
    }
}

/// 当前用户在各地址簿中的成员权限（ab_id -> permission）。
fn member_permissions(conn: &Connection, user_id: i64) -> HashMap<i64, i64> {
    let mut out = HashMap::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT ab_id, permission FROM api_addressbookmember WHERE user_id = ?1")
    {
        if let Ok(rows) = stmt.query_map([user_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        }) {
            out.extend(rows.filter_map(|r| r.ok()));
        }
    }
    out
}

/// 与 services::effective_permission 等价，但用预计算的成员权限表。
fn permission_from_map(user: &User, ab: &Ab, perms: &HashMap<i64, i64>) -> i64 {
    if user.is_admin || ab.owner_id == Some(user.id) {
        return 3;
    }
    if ab.rule <= 0 {
        return 0;
    }
    perms
        .get(&ab.id)
        .copied()
        .unwrap_or(0)
        .clamp(0, 3)
        .min(ab.rule)
}

fn user_json(
    conn: &Connection,
    user: &User,
    with_count: bool,
    counts: Option<&HashMap<String, i64>>,
) -> Value {
    let count = if with_count {
        match counts {
            Some(map) => map.get(&user.id.to_string()).copied().unwrap_or(0),
            None => conn
                .query_row(
                    "SELECT COUNT(*) FROM api_rustdeskpeer WHERE uid = ?1",
                    params![user.id.to_string()],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0),
        }
    } else {
        0
    };
    user.console_json(with_count, count)
}

fn device_json(
    device: &Device,
    owners: &HashMap<String, (i64, String)>,
    online_secs: i64,
) -> Value {
    let (owner_id, owner_name) = match owners.get(&device.rid) {
        Some((oid, name)) => (Some(*oid), name.clone()),
        None => (None, String::new()),
    };
    json!({
        "rid": device.rid.clone(),
        "hostname": device.hostname.clone(),
        "username": device.username.clone(),
        "os": device.os.clone(),
        "cpu": device.cpu.clone(),
        "memory": device.memory.clone(),
        "version": device.version.clone(),
        "update_time": fmt_time(device.update_time.as_deref()),
        "online": is_online(device.update_time.as_deref(), online_secs),
        "owner": owner_name,
        "owner_id": owner_id,
    })
}

fn ab_json(conn: &Connection, ab: &Ab, with_count: bool, cache: Option<&JsonCache>) -> Value {
    let owner = match cache {
        Some(c) => ab
            .owner_id
            .and_then(|id| c.usernames.get(&id).cloned())
            .unwrap_or_default(),
        None => ab
            .owner_id
            .and_then(|id| models::get_user(conn, id))
            .map(|u| u.username)
            .unwrap_or_default(),
    };
    let mut data = json!({
        "guid": ab.guid.clone(),
        "name": ab.name.clone(),
        "owner": owner,
        "owner_id": ab.owner_id,
        "rule": ab.rule,
        "is_personal": ab.is_personal,
        "note": ab.note.clone(),
        "updated_at": fmt_time(Some(ab.updated_at.as_str())),
    });
    if with_count {
        let count: i64 = match cache {
            Some(c) => c.ab_peer_counts.get(&ab.id).copied().unwrap_or(0),
            None => conn
                .query_row(
                    "SELECT COUNT(*) FROM api_addressbookpeer WHERE ab_id = ?1",
                    params![ab.id],
                    |r| r.get(0),
                )
                .unwrap_or(0),
        };
        data["peer_count"] = json!(count);
    }
    data
}

#[derive(Clone)]
struct AbPeerRow {
    id: i64,
    rid: String,
    username: String,
    hostname: String,
    platform: String,
    alias: String,
    tags: String,
    note: String,
    password: String,
}

fn ab_peer_from_row(r: &rusqlite::Row) -> rusqlite::Result<AbPeerRow> {
    Ok(AbPeerRow {
        id: r.get(0)?,
        rid: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        username: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        hostname: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        platform: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        alias: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        tags: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        note: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        password: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
    })
}

const AB_PEER_COLUMNS: &str = "id, rid, username, hostname, platform, alias, tags, note, password";

/// 地址簿联系人列表：关键字过滤、总数与分页下推 SQL（对齐 Python `ab.peers.filter(...)` + `_paginate`）。
fn load_ab_peers_page(
    conn: &Connection,
    ab_id: i64,
    pat: Option<&str>,
    size: i64,
    offset: i64,
) -> (i64, Vec<AbPeerRow>) {
    let (where_sql, binds): (String, Vec<rusqlite::types::Value>) = match pat {
        Some(p) => (
            "WHERE ab_id = ?1 AND (rid LIKE ?2 ESCAPE '\\' OR alias LIKE ?2 ESCAPE '\\' OR hostname LIKE ?2 ESCAPE '\\' OR username LIKE ?2 ESCAPE '\\')".to_string(),
            vec![ab_id.into(), p.to_string().into()],
        ),
        None => ("WHERE ab_id = ?1".to_string(), vec![ab_id.into()]),
    };
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM api_addressbookpeer {where_sql}"),
            rusqlite::params_from_iter(binds.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut out = Vec::new();
    let sql = format!(
        "SELECT {} FROM api_addressbookpeer {where_sql} ORDER BY alias, rid LIMIT ? OFFSET ?",
        AB_PEER_COLUMNS
    );
    let mut page_binds = binds.clone();
    page_binds.push(size.into());
    page_binds.push(offset.into());
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (total, out);
    };
    if let Ok(iter) = stmt.query_map(
        rusqlite::params_from_iter(page_binds.iter()),
        ab_peer_from_row,
    ) {
        out.extend(iter.filter_map(|r| r.ok()));
    }
    (total, out)
}

fn load_ab_peer(conn: &Connection, ab_id: i64, rid: &str) -> Option<AbPeerRow> {
    let sql = format!(
        "SELECT {} FROM api_addressbookpeer WHERE ab_id = ?1 AND rid = ?2 LIMIT 1",
        AB_PEER_COLUMNS
    );
    conn.query_row(&sql, params![ab_id, rid], ab_peer_from_row)
        .optional()
        .ok()
        .flatten()
}

fn ab_peer_json(peer: &AbPeerRow, info: Option<&crate::api_client::DevInfo>) -> Value {
    let tags: Vec<Value> = peer
        .tags
        .split(',')
        .filter(|t| !t.is_empty())
        .map(|t| json!(t))
        .collect();
    let username = if peer.username.is_empty() {
        info.map(|i| i.username.clone()).unwrap_or_default()
    } else {
        peer.username.clone()
    };
    let hostname = if peer.hostname.is_empty() {
        info.map(|i| i.hostname.clone()).unwrap_or_default()
    } else {
        peer.hostname.clone()
    };
    let platform = if peer.platform.is_empty() {
        info.map(|i| i.platform.clone()).unwrap_or_default()
    } else {
        peer.platform.clone()
    };
    json!({
        "id": peer.rid.clone(),
        "alias": peer.alias.clone(),
        "username": username,
        "hostname": hostname,
        "platform": platform,
        "tags": tags,
        "note": peer.note.clone(),
        "has_password": !peer.password.is_empty(),
    })
}

fn tag_json(name: &str, color: i64) -> Value {
    json!({ "name": name, "color": normalize_color(Some(&Value::from(color)), name) })
}

#[derive(Clone)]
struct Group {
    id: i64,
    guid: String,
    name: String,
    note: String,
    owner_id: Option<i64>,
}

fn group_from_row(r: &rusqlite::Row) -> rusqlite::Result<Group> {
    Ok(Group {
        id: r.get(0)?,
        guid: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        note: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        owner_id: r.get(4)?,
    })
}

const GROUP_COLUMNS: &str = "id, guid, name, note, owner_id, updated_at";

fn load_group_by_id(conn: &Connection, id: i64) -> Option<Group> {
    let sql = format!(
        "SELECT {} FROM api_devicegroup WHERE id = ?1",
        GROUP_COLUMNS
    );
    conn.query_row(&sql, [id], group_from_row)
        .optional()
        .ok()
        .flatten()
}

fn load_group_by_guid(conn: &Connection, guid: &str) -> Option<Group> {
    let sql = format!(
        "SELECT {} FROM api_devicegroup WHERE guid = ?1",
        GROUP_COLUMNS
    );
    conn.query_row(&sql, [guid], group_from_row)
        .optional()
        .ok()
        .flatten()
}

/// 分组列表：可见性过滤、总数与分页全部下推 SQL（对齐 Python `_visible_groups` 的排序与分页）。
fn load_groups_page(conn: &Connection, user: &User, size: i64, offset: i64) -> (i64, Vec<Group>) {
    let where_sql = if user.is_admin {
        ""
    } else {
        "WHERE owner_id = ?1 OR owner_id IS NULL"
    };
    let count_sql = format!("SELECT COUNT(*) FROM api_devicegroup {where_sql}");
    let total: i64 = if user.is_admin {
        conn.query_row(&count_sql, [], |r| r.get(0)).unwrap_or(0)
    } else {
        conn.query_row(&count_sql, [user.id], |r| r.get(0))
            .unwrap_or(0)
    };
    let mut out = Vec::new();
    let sql = format!(
        "SELECT {} FROM api_devicegroup {where_sql} ORDER BY updated_at DESC, name ASC LIMIT ? OFFSET ?",
        GROUP_COLUMNS
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return (total, out);
    };
    let rows = if user.is_admin {
        stmt.query_map(params![size, offset], group_from_row)
    } else {
        stmt.query_map(params![user.id, size, offset], group_from_row)
    };
    if let Ok(iter) = rows {
        out.extend(iter.filter_map(|r| r.ok()));
    }
    (total, out)
}

fn group_json(conn: &Connection, group: &Group, cache: Option<&JsonCache>) -> Value {
    let owner = match cache {
        Some(c) => group
            .owner_id
            .and_then(|id| c.usernames.get(&id).cloned())
            .unwrap_or_default(),
        None => group
            .owner_id
            .and_then(|id| models::get_user(conn, id))
            .map(|u| u.username)
            .unwrap_or_default(),
    };
    let member_count: i64 = match cache {
        Some(c) => c.group_member_counts.get(&group.id).copied().unwrap_or(0),
        None => conn
            .query_row(
                "SELECT COUNT(*) FROM api_devicegrouppeer WHERE group_id = ?1",
                params![group.id],
                |r| r.get(0),
            )
            .unwrap_or(0),
    };
    json!({
        "guid": group.guid.clone(),
        "name": group.name.clone(),
        "owner": owner,
        "owner_id": group.owner_id,
        "member_count": member_count,
        "note": group.note.clone(),
    })
}

/// 用户名下的 rid；管理员返回 None 表示不限。
fn my_rids(conn: &Connection, user: &User) -> Option<HashSet<String>> {
    if user.is_admin {
        return None;
    }
    Some(models::owned_rids(conn, user.id).into_iter().collect())
}

fn visible_abs(conn: &Connection, user: &User) -> Vec<Ab> {
    let mut books: Vec<Ab> = services::accessible_ab_rows(conn, user);
    // 对应 order_by("is_personal", "-updated_at")
    books.sort_by(|a, b| {
        a.is_personal
            .cmp(&b.is_personal)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    books
}

/// 当前用户可操作的 rid：名下设备 + 可见地址簿中的联系人；管理员返回 None。
fn visible_rids(conn: &Connection, user: &User) -> Option<HashSet<String>> {
    if user.is_admin {
        return None;
    }
    let mut rids: HashSet<String> = models::owned_rids(conn, user.id).into_iter().collect();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT p.rid FROM api_addressbookpeer p WHERE p.ab_id IN (SELECT a.id FROM api_addressbook a LEFT JOIN api_addressbookmember m ON m.ab_id = a.id AND m.user_id = ?2 WHERE a.owner_id = ?1 OR (m.id IS NOT NULL AND a.rule > 0))",
    ) {
        if let Ok(rows) = stmt.query_map(params![user.id, user.id], |r| r.get::<_, String>(0)) {
            for rid in rows.filter_map(|r| r.ok()) {
                rids.insert(rid);
            }
        }
    }
    Some(rids)
}

/// rid -> (user_id, username)，以 RustDeskPeer 绑定关系为准。
fn device_owner_map(conn: &Connection) -> HashMap<String, (i64, String)> {
    let mut mapping: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT rid, uid FROM api_rustdeskpeer ORDER BY username DESC")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        }) {
            for (rid, uid) in rows.filter_map(|r| r.ok()) {
                if !uid.is_empty() && !mapping.contains_key(&rid) {
                    mapping.insert(rid, uid);
                }
            }
        }
    }
    let mut names: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, username FROM api_userprofile") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        {
            for (id, username) in rows.filter_map(|r| r.ok()) {
                names.insert(id.to_string(), username);
            }
        }
    }
    let mut out = HashMap::new();
    for (rid, uid) in mapping {
        let owner_id = uid.parse::<i64>().unwrap_or(0);
        let name = names.get(&uid).cloned().unwrap_or_default();
        out.insert(rid, (owner_id, name));
    }
    out
}

fn create_shared_ab(
    conn: &Connection,
    owner: &User,
    name: &str,
    note: &str,
    rule: i64,
) -> Result<Ab, String> {
    let name = truncate_chars(name.trim(), 64);
    if name.is_empty() {
        return Err("地址簿名称不能为空".to_string());
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbook WHERE owner_id = ?1 AND is_personal = 0 AND name = ?2 LIMIT 1",
            params![owner.id, name],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if exists.is_some() {
        return Err("地址簿名称已存在".to_string());
    }
    let guid = services::new_guid();
    let t = fmt_dt(&now());
    let res = conn.execute(
        "INSERT INTO api_addressbook (guid, name, note, info, rule, is_personal, created_at, updated_at, owner_id) VALUES (?1, ?2, ?3, '', ?4, 0, ?5, ?5, ?6)",
        params![guid, name, truncate_chars(note, 200), rule.clamp(0, 3), t, owner.id],
    );
    if res.is_err() {
        return Err("地址簿名称已存在".to_string());
    }
    services::ab_by_id(conn, conn.last_insert_rowid()).ok_or_else(|| "地址簿创建失败".to_string())
}

fn rename_shared_ab(conn: &Connection, ab: &Ab, name: &str) -> Result<(), String> {
    let name = truncate_chars(name.trim(), 64);
    if name.is_empty() {
        return Err("地址簿名称不能为空".to_string());
    }
    if ab.is_personal {
        return Err("个人地址簿不能改名".to_string());
    }
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbook WHERE owner_id IS ?1 AND is_personal = 0 AND name = ?2 AND id <> ?3 LIMIT 1",
            params![ab.owner_id, name, ab.id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if dup.is_some() {
        return Err("地址簿名称已存在".to_string());
    }
    conn.execute(
        "UPDATE api_addressbook SET name = ?1, updated_at = ?2 WHERE id = ?3",
        params![name, fmt_dt(&now()), ab.id],
    )
    .map_err(|_| "地址簿名称已存在".to_string())?;
    Ok(())
}

fn create_group(
    conn: &Connection,
    owner_id: Option<i64>,
    name: &str,
    note: &str,
) -> Result<Group, String> {
    let name = truncate_chars(name.trim(), 64);
    if name.is_empty() {
        return Err("分组名称不能为空".to_string());
    }
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_devicegroup WHERE owner_id IS ?1 AND name = ?2 LIMIT 1",
            params![owner_id, name],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if dup.is_some() {
        return Err("分组名称已存在".to_string());
    }
    let guid = services::new_guid();
    let t = fmt_dt(&now());
    let res = conn.execute(
        "INSERT INTO api_devicegroup (guid, name, note, created_at, updated_at, owner_id) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
        params![guid, name, truncate_chars(note, 200), t, owner_id],
    );
    if res.is_err() {
        return Err("分组名称已存在".to_string());
    }
    load_group_by_id(conn, conn.last_insert_rowid()).ok_or_else(|| "分组创建失败".to_string())
}

fn rename_group(conn: &Connection, group: &Group, name: &str) -> Result<(), String> {
    let name = truncate_chars(name.trim(), 64);
    if name.is_empty() {
        return Err("分组名称不能为空".to_string());
    }
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_devicegroup WHERE owner_id IS ?1 AND name = ?2 AND id <> ?3 LIMIT 1",
            params![group.owner_id, name, group.id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if dup.is_some() {
        return Err("分组名称已存在".to_string());
    }
    conn.execute(
        "UPDATE api_devicegroup SET name = ?1, updated_at = ?2 WHERE id = ?3",
        params![name, fmt_dt(&now()), group.id],
    )
    .map_err(|_| "分组名称已存在".to_string())?;
    Ok(())
}

/// 把设备 rid 挂到 user 名下：RustDeskPeer + 个人地址簿联系人（force=True 覆盖归属）。
fn bind_device_force(conn: &Connection, user: &User, rid: &str) {
    if rid.is_empty() {
        return;
    }
    if let Err(e) = conn.execute("DELETE FROM api_rustdeskpeer WHERE rid = ?1", params![rid]) {
        eprintln!("绑定设备前清理旧归属失败：{}", e);
    }
    if let Err(e) = conn.execute("DELETE FROM api_rustdesktoken WHERE rid = ?1", params![rid]) {
        eprintln!("绑定设备前清理旧令牌失败：{}", e);
    }
    let device = models::latest_device(conn, rid);
    let username_src = match &device {
        Some(d) if !d.username.is_empty() => d.username.clone(),
        _ => user.username.clone(),
    };
    let username = truncate_chars(&username_src, 20);
    let hostname = truncate_chars(
        device.as_ref().map(|d| d.hostname.as_str()).unwrap_or(""),
        30,
    );
    let uid_text = user.id.to_string();
    let res = conn.execute(
        "INSERT INTO api_rustdeskpeer (uid, username, hostname, alias, platform, tags, rhash, rid) VALUES (?1, ?2, ?3, '', '', '', '', ?4)",
        params![uid_text, username, hostname, rid],
    );
    if res.is_err() {
        return;
    }
    let Some(ab) = services::ensure_personal_ab(conn, user) else {
        return;
    };
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbookpeer WHERE ab_id = ?1 AND rid = ?2",
            params![ab.id, rid],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if exists.is_none() {
        let t = fmt_dt(&now());
        if let Err(e) = conn.execute(
            "INSERT OR IGNORE INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) VALUES (?1, ?2, '', '', ?3, ?4, '', '', '', '', '', ?5, ?5)",
            params![ab.id, rid, username, hostname, t],
        ) {
            eprintln!("绑定设备时写入个人地址簿失败：{}", e);
        }
    }
}

// ---------------------------------------------------------------------------
// 认证接口：setup / register / login / login-options / logout
// ---------------------------------------------------------------------------

/// 仅允许持有部署方初始化密钥的人创建首个管理员。
pub async fn setup(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || setup_sync(&state, &ctx)).await
}

fn setup_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    if ctx.method == Method::GET {
        let needs_setup = models::count_users(&conn) == 0;
        let setup_token = state.cfg.web_setup_token.clone();
        let setup_enabled = setup_token.chars().count() >= 32;
        let resp = util::json_ok(json!({
            "ok": true,
            "needs_setup": needs_setup,
            "web_setup_enabled": setup_enabled && needs_setup,
            "allow_registration": allow_registration(&conn, state),
        }));
        return attach_csrf(resp, state, ctx, session.as_ref());
    }
    if ctx.method != Method::POST {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    if models::count_users(&conn) != 0 {
        return fail("系统已初始化", StatusCode::FORBIDDEN, None);
    }
    if throttle::too_many(
        state,
        "setup",
        &ctx.ip,
        state.cfg.setup_max_per_hour,
        3600,
        "",
    ) {
        return fail(
            "尝试次数过多，请稍后再试",
            StatusCode::TOO_MANY_REQUESTS,
            None,
        );
    }
    let data = ctx.dict_body();
    let setup_token = state.cfg.web_setup_token.clone();
    let setup_enabled = setup_token.chars().count() >= 32;
    let provided_token = data.get("setup_token").and_then(|v| v.as_str());
    let token_ok = setup_enabled
        && match provided_token {
            Some(t) => crypto::constant_time_eq(t.as_bytes(), setup_token.as_bytes()),
            None => false,
        };
    if !token_ok {
        throttle::hit(state, "setup", &ctx.ip, 3600, "");
        return fail("需要有效的部署初始化密钥", StatusCode::FORBIDDEN, None);
    }
    let username_raw = match or_empty_strict(data.get("username")) {
        Ok(v) => v,
        Err(_) => return bad("用户名或密码格式错误"),
    };
    let password = match or_empty_strict(data.get("password")) {
        Ok(v) => v,
        Err(_) => return bad("用户名或密码格式错误"),
    };
    let username = username_raw.trim().to_string();
    let ulen = username.chars().count();
    if !(3..=50).contains(&ulen) || password.chars().count() < 8 {
        return bad("用户名长度需在 3~50 位之间，密码至少 8 位");
    }
    let dummy = dummy_user(&username);
    if let Some(problem) = password_problem(&password, Some(&dummy)) {
        return bad(&problem);
    }
    let display_name = match data.get("display_name") {
        None | Some(Value::Null) => username.clone(),
        Some(Value::String(s)) if s.is_empty() => username.clone(),
        Some(Value::String(s)) => s.clone(),
        Some(v) if !py_truthy(Some(v)) => username.clone(),
        Some(_) => return bad("显示名最多 64 个字符"),
    };
    if display_name.chars().count() > 64 {
        return bad("显示名最多 64 个字符");
    }
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(_) => return server_error(),
    };
    let claimed = tx
        .execute(
            "INSERT OR IGNORE INTO api_systemsetting (key, updated_at, value) VALUES ('web_setup_completed', ?1, '')",
            params![fmt_dt(&now())],
        )
        .unwrap_or(0)
        == 1;
    if !claimed || models::count_users(&tx) != 0 {
        return fail("系统已初始化", StatusCode::FORBIDDEN, None);
    }
    let hash = crypto::hash_password(&password);
    let res = tx.execute(
        "INSERT INTO api_userprofile (password, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject) \
         VALUES (?1, 1, ?2, '', '', 1, '', '', 1, 1, '', ?3, '', '', 1, '', '')",
        params![hash, username, display_name],
    );
    if res.is_err() {
        return server_error();
    }
    let user_id = tx.last_insert_rowid();
    if tx.commit().is_err() {
        return server_error();
    }
    // 初始化已完成：立刻删除部署密钥文件并移出环境，不再保留可用凭据。
    let _ = std::fs::remove_file(state.cfg.data_dir.join("setup_token"));
    std::env::remove_var("WEB_SETUP_TOKEN");
    let Some(user) = models::get_user(&conn, user_id) else {
        return server_error();
    };
    let Some(session) = create_console_session(state, &conn, user.id) else {
        return server_error();
    };
    let resp = util::json_ok(json!({ "ok": true, "user": user_json(&conn, &user, false, None) }));
    attach_session(resp, state, &session)
}

/// 自助注册（登录页入口，受「允许注册」开关控制）。
pub async fn register(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || register_sync(&state, &ctx)).await
}

fn register_sync(state: &AppState, ctx: &Ctx) -> Response {
    if let Err(r) = csrf_guard(state, ctx) {
        return r;
    }
    if ctx.method != Method::POST {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    if !allow_registration(&conn, state) {
        return bad("当前未开放注册，请联系管理员");
    }
    if models::count_users(&conn) == 0 {
        return bad("系统尚未初始化，请先创建管理员");
    }
    let data = ctx.dict_body();
    let (raw_username, password) = match (data.get("username"), data.get("password")) {
        (Some(Value::String(u)), Some(Value::String(p))) => (u.clone(), p.clone()),
        _ => return bad("用户名或密码格式错误"),
    };
    let username = raw_username.trim().to_string();
    if !(3..=50).contains(&username.chars().count()) {
        return bad_field("用户名长度需在 3~50 位之间", "username");
    }
    if password.chars().count() < 8 {
        return bad_field("密码至少 8 位", "password");
    }
    let dummy = dummy_user(&username);
    if let Some(problem) = password_problem(&password, Some(&dummy)) {
        return bad_field(&problem, "password");
    }
    if throttle::too_many(
        state,
        "register",
        &ctx.ip,
        state.cfg.register_max_per_hour,
        3600,
        "",
    ) {
        return fail(
            "该网络注册次数已达上限，请稍后再试或联系管理员",
            StatusCode::TOO_MANY_REQUESTS,
            None,
        );
    }
    throttle::hit(state, "register", &ctx.ip, 3600, "");
    if models::get_user_by_username(&conn, &username).is_some() {
        return bad_field("用户名已存在", "username");
    }
    let hash = crypto::hash_password(&password);
    let res = conn.execute(
        "INSERT INTO api_userprofile (password, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject) \
         VALUES (?1, 0, ?2, '', '', 1, '', '', 1, 0, '', ?3, '', '', 1, '', '')",
        params![hash, username, username],
    );
    if res.is_err() {
        return bad_field("用户名已存在", "username");
    }
    let user_id = conn.last_insert_rowid();
    let Some(user) = models::get_user(&conn, user_id) else {
        return server_error();
    };
    let Some(session) = create_console_session(state, &conn, user.id) else {
        return server_error();
    };
    let resp = util::json_ok(json!({ "ok": true, "user": user_json(&conn, &user, false, None) }));
    attach_session(resp, state, &session)
}

pub async fn console_login(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_login_sync(&state, &ctx)).await
}

fn console_login_sync(state: &AppState, ctx: &Ctx) -> Response {
    if let Err(r) = csrf_guard(state, ctx) {
        return r;
    }
    if ctx.method != Method::POST {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let data = ctx.dict_body();
    let username = or_empty(data.get("username")).trim().to_string();
    let password = or_empty(data.get("password"));
    if username.is_empty() || password.is_empty() {
        return bad("请输入用户名和密码");
    }
    if throttle::blocked(state, "console", &ctx.ip, &username)
        || throttle::ip_blocked(state, "console", &ctx.ip)
    {
        return fail(
            "尝试次数过多，请稍后再试",
            StatusCode::TOO_MANY_REQUESTS,
            None,
        );
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let user = models::get_user_by_username(&conn, &username);
    let verified = match &user {
        Some(u) => u.is_active && crypto::verify_password(&password, &u.password),
        None => false,
    };
    if !verified {
        throttle::fail(state, "console", &ctx.ip, &username);
        throttle::ip_fail(state, "console", &ctx.ip);
        return bad("用户名或密码错误");
    }
    let Some(mut user) = user else {
        return bad("用户名或密码错误");
    };
    throttle::reset(state, "console", &ctx.ip, &username);
    if !user.is_active {
        return bad("账号已被禁用");
    }
    let t = fmt_dt(&now());
    must!(conn.execute(
        "UPDATE api_userprofile SET last_login = ?1 WHERE id = ?2",
        params![t, user.id],
    ));
    user.last_login = Some(t);
    if let Some(old) = auth::session_from_headers(state, &ctx.headers) {
        auth::delete_session(&conn, &old.key);
    }
    let Some(session) = create_console_session(state, &conn, user.id) else {
        return server_error();
    };
    let resp = util::json_ok(json!({ "ok": true, "user": user_json(&conn, &user, false, None) }));
    attach_session(resp, state, &session)
}

/// GET /api/console/login-options：登录页可用的第三方登录方式（匿名可读）。
pub async fn console_login_options(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_login_options_sync(&state, &ctx)).await
}

fn console_login_options_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if ctx.method != Method::GET {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let providers = crate::api_oidc::console_options(&conn);
    let resp = util::json_ok(json!({ "ok": true, "providers": providers }));
    attach_csrf(resp, state, ctx, session.as_ref())
}

pub async fn console_logout(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_logout_sync(&state, &ctx)).await
}

fn console_logout_sync(state: &AppState, ctx: &Ctx) -> Response {
    if let Err(r) = csrf_guard(state, ctx) {
        return r;
    }
    if ctx.method != Method::POST {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let session = auth::session_from_headers(state, &ctx.headers);
    if let Ok(conn) = state.pool.get() {
        if let Some(s) = &session {
            if let Some(u) = models::get_user(&conn, s.user_id) {
                let rid = web_token_rid(&s.key);
                must!(conn.execute(
                    "DELETE FROM api_rustdesktoken WHERE uid = ?1 AND rid = ?2",
                    params![u.id.to_string(), rid],
                ));
            }
            auth::delete_session(&conn, &s.key);
        }
    }
    let mut resp = ok_only();
    resp = add_cookie(
        resp,
        "sessionid=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
    );
    resp = add_cookie(
        resp,
        "rdweb=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
    );
    let new_csrf = crypto::generate_token();
    add_cookie(resp, &csrf_cookie_value(state, &new_csrf))
}

// ---------------------------------------------------------------------------
// 个人资料 / 版本 / 改密
// ---------------------------------------------------------------------------

pub async fn console_me(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_me_sync(&state, &ctx)).await
}

fn console_me_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_session, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method == Method::PATCH || ctx.method == Method::PUT || ctx.method == Method::POST {
        let data = ctx.dict_body();
        let mut fields: Vec<&'static str> = Vec::new();
        let mut display_name = user.display_name.clone();
        let mut email = user.email.clone();
        if let Some(v) = data.get("display_name") {
            let name = match or_empty_strict(Some(v)) {
                Ok(s) => s.trim().to_string(),
                Err(_) => return bad("参数错误"),
            };
            if name.chars().count() > 64 {
                return bad("显示名最多 64 个字符");
            }
            display_name = if name.is_empty() {
                user.username.clone()
            } else {
                name
            };
            fields.push("display_name");
        }
        if let Some(v) = data.get("email") {
            let mail = match or_empty_strict(Some(v)) {
                Ok(s) => s.trim().to_string(),
                Err(_) => return bad("参数错误"),
            };
            if !mail.is_empty() {
                let domain = mail.rsplit('@').next().unwrap_or("");
                if mail.chars().count() > 254 || !mail.contains('@') || !domain.contains('.') {
                    return bad("邮箱格式不正确");
                }
            }
            email = mail;
            fields.push("email");
        }
        if fields.is_empty() {
            return bad("没有需要更新的字段");
        }
        let res = conn.execute(
            "UPDATE api_userprofile SET display_name = ?1, email = ?2 WHERE id = ?3",
            params![display_name, email, user.id],
        );
        if res.is_err() {
            return server_error();
        }
        let mut updated = user.clone();
        updated.display_name = display_name;
        updated.email = email;
        return util::json_ok(
            json!({ "ok": true, "user": user_json(&conn, &updated, false, None) }),
        );
    }
    util::json_ok(json!({ "user": user_json(&conn, &user, false, None) }))
}

fn semver(value: &str) -> Vec<i64> {
    let mut nums: Vec<i64> = Vec::new();
    let mut cur = String::new();
    for ch in value.trim_start_matches('v').chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            nums.push(cur.parse::<i64>().unwrap_or(0));
            cur.clear();
            if nums.len() == 3 {
                break;
            }
        }
    }
    if !cur.is_empty() && nums.len() < 3 {
        nums.push(cur.parse::<i64>().unwrap_or(0));
    }
    if nums.is_empty() {
        nums.push(0);
    }
    nums
}

async fn latest_release(state: &AppState) -> Value {
    const CACHE_KEY: &str = "console:latest-release";
    if let Some(cached) = state.cache_get_json(CACHE_KEY) {
        if cached.is_object() {
            return cached;
        }
    }
    let mut tag = String::new();
    let mut url = String::new();
    let mut error = String::new();
    let sent = state
        .http
        .get("https://api.github.com/repos/yunxilyf/rustdesk-api/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "rustdesk-api-console")
        .timeout(std::time::Duration::from_secs(4))
        .send()
        .await;
    match sent {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                error = truncate_chars(
                    &format!(
                        "HTTP Error {}: {}",
                        status.as_u16(),
                        status.canonical_reason().unwrap_or("")
                    ),
                    200,
                );
            } else {
                match resp.text().await {
                    Ok(text) => match serde_json::from_str::<Value>(&text) {
                        Ok(payload) => {
                            tag = payload
                                .get("tag_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let release_url = payload
                                .get("html_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            // 只接受 GitHub 的 https 链接，避免把不可信 scheme 塞进前端 href。
                            url = if release_url.starts_with("https://github.com/") {
                                release_url
                            } else {
                                String::new()
                            };
                        }
                        Err(e) => error = truncate_chars(&e.to_string(), 200),
                    },
                    Err(e) => error = truncate_chars(&e.to_string(), 200),
                }
            }
        }
        Err(e) => error = truncate_chars(&e.to_string(), 200),
    }
    let result = json!({ "tag": tag, "url": url, "error": error });
    state.cache_set_json(CACHE_KEY, &result, 600);
    result
}

/// 返回当前版本，并尝试检查 GitHub 上是否有更新（结果缓存 10 分钟）。
pub async fn console_version(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let session = match csrf_guard(&state, &ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    {
        let Ok(conn) = state.pool.get() else {
            return server_error();
        };
        if let Err(r) = login_guard(&conn, &ctx, session) {
            return r;
        }
    }
    if ctx.method != Method::GET {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let latest = latest_release(&state).await;
    let current = APP_VERSION.trim_start_matches('v').to_string();
    let latest_tag_raw = latest
        .get("tag")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let latest_tag = latest_tag_raw.trim_start_matches('v').to_string();
    let update_available = !latest_tag.is_empty() && semver(&latest_tag) > semver(&current);
    util::json_ok(json!({
        "ok": true,
        "version": APP_VERSION,
        "latest": latest_tag_raw,
        "update_available": update_available,
        "release_url": latest.get("url").cloned().unwrap_or_else(|| json!("")),
        "error": latest.get("error").cloned().unwrap_or_else(|| json!("")),
    }))
}

pub async fn console_password(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_password_sync(&state, &ctx)).await
}

fn console_password_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (session, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method != Method::PUT {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let data = ctx.dict_body();
    let old = or_empty(data.get("old"));
    if !crypto::verify_password(&old, &user.password) {
        return bad("原密码错误");
    }
    let new = or_empty(data.get("password"));
    if new.chars().count() < 8 {
        return bad("新密码至少 8 位");
    }
    if let Some(problem) = password_problem(&new, Some(&user)) {
        return bad(&problem);
    }
    let hash = crypto::hash_password(&new);
    // 改密、吊销客户端令牌、踢掉其它控制台会话、轮换当前会话 key 放在同一事务里。
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(_) => return server_error(),
    };
    if tx
        .execute(
            "UPDATE api_userprofile SET password = ?1 WHERE id = ?2",
            params![hash, user.id],
        )
        .is_err()
    {
        return server_error();
    }
    let cleanup = tx
        .execute(
            "DELETE FROM api_rustdesktoken WHERE uid = ?1",
            params![user.id.to_string()],
        )
        .and_then(|_| {
            tx.execute(
                "DELETE FROM rustdesk_session WHERE user_id = ?1 AND session_key <> ?2",
                params![user.id, session.key],
            )
        })
        .and_then(|_| {
            tx.execute(
                "DELETE FROM rustdesk_session WHERE session_key = ?1",
                params![session.key],
            )
        });
    if cleanup.is_err() {
        return server_error();
    }
    let new_session = match auth::create_session(&tx, user.id, state.cfg.session_cookie_age) {
        Ok(s) => s,
        Err(_) => return server_error(),
    };
    if tx.commit().is_err() {
        return server_error();
    }
    let resp = ok_only();
    attach_session(resp, state, &new_session)
}

// ---------------------------------------------------------------------------
// 用户管理
// ---------------------------------------------------------------------------

pub async fn users(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || users_sync(&state, &ctx)).await
}

fn users_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, _admin) = match admin_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method == Method::GET {
        let (current, size) = page_params(&ctx.query, 20, 200);
        let offset = (current - 1).saturating_mul(size).max(0);
        let pat = like_sql(&ctx.q("keyword"));
        let (total, page) = models::list_users_page(&conn, pat.as_deref(), size, offset);
        let cache = JsonCache::load(&conn);
        let rows: Vec<Value> = page
            .iter()
            .map(|u| user_json(&conn, u, true, Some(&cache.user_peer_counts)))
            .collect();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    if ctx.method == Method::POST {
        let data = ctx.dict_body();
        let username = or_empty(data.get("username")).trim().to_string();
        let password = or_empty(data.get("password"));
        if username.chars().count() < 3 {
            return bad("用户名至少 3 位");
        }
        if password.chars().count() < 8 {
            return bad("密码至少 8 位");
        }
        if let Some(problem) = password_problem(&password, None) {
            return bad(&problem);
        }
        if models::get_user_by_username(&conn, &username).is_some() {
            return bad("用户名已存在");
        }
        let display_name = or_empty(data.get("display_name"));
        let email = or_empty(data.get("email"));
        let note = or_empty(data.get("note"));
        let is_admin = py_truthy(data.get("is_admin"));
        let is_active = bool_field(&data, "is_active", true);
        let hash = crypto::hash_password(&password);
        let res = conn.execute(
            "INSERT INTO api_userprofile (password, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject) \
             VALUES (?1, 0, ?2, '', '', 1, '', '', ?3, ?4, '', ?5, ?6, ?7, 1, '', '')",
            params![
                hash,
                username,
                if is_active { 1 } else { 0 },
                if is_admin { 1 } else { 0 },
                display_name,
                email,
                note
            ],
        );
        if res.is_err() {
            return server_error();
        }
        let id = conn.last_insert_rowid();
        return util::json_ok(json!({ "ok": true, "id": id }));
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn user_detail(
    State(state): State<Arc<AppState>>,
    Path(uid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || user_detail_sync(&state, &ctx, uid)).await
}

fn user_detail_sync(state: &AppState, ctx: &Ctx, uid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, current) = match admin_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_id = uid.parse::<i64>().ok();
    let Some(user) = target_id.and_then(|id| models::get_user(&conn, id)) else {
        return fail("用户不存在", StatusCode::NOT_FOUND, None);
    };
    if ctx.method == Method::GET {
        return util::json_ok(json!({ "user": user_json(&conn, &user, true, None) }));
    }
    if ctx.method == Method::PUT {
        let data = ctx.dict_body();
        let mut display_name = user.display_name.clone();
        let mut email = user.email.clone();
        let mut note = user.note.clone();
        if let Some(v) = data.get("display_name") {
            display_name = or_empty(Some(v));
        }
        if let Some(v) = data.get("email") {
            email = or_empty(Some(v));
        }
        if let Some(v) = data.get("note") {
            note = or_empty(Some(v));
        }
        let mut is_admin = user.is_admin;
        let mut is_superuser = user.is_superuser;
        if data.get("is_admin").is_some() {
            let val = py_truthy(data.get("is_admin"));
            if user.id == current.id && !val {
                return bad("不能取消自己的管理员权限");
            }
            is_admin = val;
            is_superuser = val;
        }
        let mut is_active = user.is_active;
        if data.get("is_active").is_some() {
            let val = py_truthy(data.get("is_active"));
            if user.id == current.id && !val {
                return bad("不能禁用自己的账号");
            }
            is_active = val;
        }
        let password = or_empty(data.get("password"));
        let mut new_hash: Option<String> = None;
        if !password.is_empty() {
            if password.chars().count() < 8 {
                return bad("密码至少 8 位");
            }
            if let Some(problem) = password_problem(&password, Some(&user)) {
                return bad(&problem);
            }
            new_hash = Some(crypto::hash_password(&password));
        }
        let tx = match conn.unchecked_transaction() {
            Ok(t) => t,
            Err(_) => return server_error(),
        };
        let res = match &new_hash {
            Some(h) => tx.execute(
                "UPDATE api_userprofile SET display_name=?1, email=?2, note=?3, is_admin=?4, is_superuser=?5, is_active=?6, password=?7 WHERE id=?8",
                params![
                    display_name,
                    email,
                    note,
                    if is_admin { 1 } else { 0 },
                    if is_superuser { 1 } else { 0 },
                    if is_active { 1 } else { 0 },
                    h,
                    user.id
                ],
            ),
            None => tx.execute(
                "UPDATE api_userprofile SET display_name=?1, email=?2, note=?3, is_admin=?4, is_superuser=?5, is_active=?6 WHERE id=?7",
                params![
                    display_name,
                    email,
                    note,
                    if is_admin { 1 } else { 0 },
                    if is_superuser { 1 } else { 0 },
                    if is_active { 1 } else { 0 },
                    user.id
                ],
            ),
        };
        if res.is_err() {
            return server_error();
        }
        if (new_hash.is_some() || !is_active)
            && tx
                .execute(
                    "DELETE FROM api_rustdesktoken WHERE uid = ?1",
                    params![user.id.to_string()],
                )
                .is_err()
        {
            return server_error();
        }
        // 管理员重置密码后，目标用户所有控制台会话立即失效（对齐 原 Python 版 的 auth hash 失配）。
        if new_hash.is_some()
            && tx
                .execute(
                    "DELETE FROM rustdesk_session WHERE user_id = ?1",
                    params![user.id],
                )
                .is_err()
        {
            return server_error();
        }
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        if user.id == current.id {
            return bad("不能删除自己");
        }
        let tx = match conn.unchecked_transaction() {
            Ok(t) => t,
            Err(_) => return server_error(),
        };
        let uid_text = user.id.to_string();
        if tx
            .execute(
                "DELETE FROM api_rustdesktoken WHERE uid = ?1",
                params![uid_text],
            )
            .is_err()
        {
            return server_error();
        }
        let mut owned: Vec<String> = Vec::new();
        if let Ok(mut stmt) = tx.prepare("SELECT rid FROM api_rustdeskpeer WHERE uid = ?1") {
            if let Ok(rows) = stmt.query_map([&uid_text], |r| r.get::<_, String>(0)) {
                owned.extend(rows.filter_map(|r| r.ok()));
            }
        }
        for rid in &owned {
            must!(tx.execute("DELETE FROM api_rustdesktoken WHERE rid = ?1", params![rid]));
        }
        must!(tx.execute(
            "DELETE FROM api_rustdeskpeer WHERE uid = ?1",
            params![uid_text],
        ));
        // 级联清理该用户拥有的地址簿与分组（原 Python 版 外键 CASCADE 的等价处理）
        let mut ab_ids: Vec<i64> = Vec::new();
        if let Ok(mut stmt) = tx.prepare("SELECT id FROM api_addressbook WHERE owner_id = ?1") {
            if let Ok(rows) = stmt.query_map([user.id], |r| r.get::<_, i64>(0)) {
                ab_ids.extend(rows.filter_map(|r| r.ok()));
            }
        }
        for ab_id in &ab_ids {
            must!(tx.execute(
                "DELETE FROM api_addressbookpeer WHERE ab_id = ?1",
                params![ab_id],
            ));
            must!(tx.execute(
                "DELETE FROM api_addressbooktag WHERE ab_id = ?1",
                params![ab_id],
            ));
            must!(tx.execute(
                "DELETE FROM api_addressbookmember WHERE ab_id = ?1",
                params![ab_id],
            ));
        }
        must!(tx.execute(
            "DELETE FROM api_addressbook WHERE owner_id = ?1",
            params![user.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_addressbookmember WHERE user_id = ?1",
            params![user.id],
        ));
        let mut gids: Vec<i64> = Vec::new();
        if let Ok(mut stmt) = tx.prepare("SELECT id FROM api_devicegroup WHERE owner_id = ?1") {
            if let Ok(rows) = stmt.query_map([user.id], |r| r.get::<_, i64>(0)) {
                gids.extend(rows.filter_map(|r| r.ok()));
            }
        }
        for gid in &gids {
            must!(tx.execute(
                "DELETE FROM api_devicegrouppeer WHERE group_id = ?1",
                params![gid],
            ));
        }
        must!(tx.execute(
            "DELETE FROM api_devicegroup WHERE owner_id = ?1",
            params![user.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_useroauth WHERE user_id = ?1",
            params![user.id],
        ));
        must!(tx.execute(
            "UPDATE api_oidclogin SET user_id = NULL WHERE user_id = ?1",
            params![user.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_userprofile WHERE id = ?1",
            params![user.id],
        ));
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

// ---------------------------------------------------------------------------
// 设备
// ---------------------------------------------------------------------------

pub async fn devices(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || devices_sync(&state, &ctx)).await
}

fn devices_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let rids = my_rids(&conn, &user);
    let owners = device_owner_map(&conn);
    let owner_filter = ctx.q("user_id");
    let status = ctx.q("status");
    let online_secs = state.cfg.device_online_seconds;
    // 过滤与分页下推到 SQL（对齐 Python 的 queryset filter/count/切片）。
    let (current, size) = page_params(&ctx.query, 20, 200);
    let offset = (current - 1).saturating_mul(size).max(0);
    let mut wheres: Vec<String> = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(own) = &rids {
        if own.is_empty() {
            wheres.push("0".to_string());
        } else {
            let mut v: Vec<&String> = own.iter().collect();
            v.sort();
            let marks = vec!["?"; v.len()].join(",");
            wheres.push(format!("d.rid IN ({marks})"));
            for r in v {
                binds.push(r.clone().into());
            }
        }
    }
    if let Some(p) = like_sql(&ctx.q("keyword")) {
        wheres.push(
            "(d.rid LIKE ? ESCAPE '\\' OR d.hostname LIKE ? ESCAPE '\\' OR d.username LIKE ? ESCAPE '\\' OR d.os LIKE ? ESCAPE '\\')".to_string(),
        );
        for _ in 0..4 {
            binds.push(p.clone().into());
        }
    }
    if !owner_filter.is_empty() {
        let mut owned: Vec<String> = owners
            .iter()
            .filter(|(_, (oid, _))| oid.to_string() == owner_filter)
            .map(|(r, _)| r.clone())
            .collect();
        owned.sort();
        if owned.is_empty() {
            wheres.push("0".to_string());
        } else {
            let marks = vec!["?"; owned.len()].join(",");
            wheres.push(format!("d.rid IN ({marks})"));
            for r in owned {
                binds.push(r.into());
            }
        }
    }
    if status == "online" || status == "offline" {
        let threshold = dt_param(&(now() - Duration::seconds(online_secs)));
        if status == "online" {
            wheres.push("d.update_time >= ?".to_string());
        } else {
            wheres.push("(d.update_time < ? OR d.update_time IS NULL)".to_string());
        }
        binds.push(threshold.into());
    }
    let latest = "d.id = (SELECT d2.id FROM api_rustdesdevice d2 WHERE d2.rid = d.rid ORDER BY d2.update_time DESC, d2.id DESC LIMIT 1)";
    let where_sql = if wheres.is_empty() {
        format!("WHERE {latest}")
    } else {
        format!("WHERE {latest} AND {}", wheres.join(" AND "))
    };
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM api_rustdesdevice d {where_sql}"),
            rusqlite::params_from_iter(binds.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let sql = format!(
        "SELECT {} FROM api_rustdesdevice d {where_sql} ORDER BY d.update_time DESC LIMIT ? OFFSET ?",
        models::DEVICE_COLUMNS
    );
    let mut list: Vec<Device> = Vec::new();
    let mut page_binds = binds.clone();
    page_binds.push(size.into());
    page_binds.push(offset.into());
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map(
            rusqlite::params_from_iter(page_binds.iter()),
            Device::from_row,
        ) {
            list.extend(rows.filter_map(|r| r.ok()));
        }
    }
    let rows: Vec<Value> = list
        .iter()
        .map(|d| device_json(d, &owners, online_secs))
        .collect();
    util::json_ok(json!({ "total": total, "list": rows }))
}

pub async fn device_owner(
    State(state): State<Arc<AppState>>,
    Path(rid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || device_owner_sync(&state, &ctx, rid)).await
}

fn device_owner_sync(state: &AppState, ctx: &Ctx, rid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, _admin) = match admin_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method != Method::PUT && ctx.method != Method::DELETE {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let data = if ctx.method == Method::PUT {
        ctx.dict_body()
    } else {
        json!({})
    };
    let uid_val = data.get("user_id");
    if ctx.method == Method::DELETE || uid_unset(uid_val) {
        must!(conn.execute("DELETE FROM api_rustdeskpeer WHERE rid = ?1", params![rid]));
        must!(conn.execute("DELETE FROM api_rustdesktoken WHERE rid = ?1", params![rid]));
        return ok_only();
    }
    let target_id = match uid_val {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        _ => None,
    };
    let Some(target) = target_id.and_then(|id| models::get_user(&conn, id)) else {
        return fail("用户不存在", StatusCode::NOT_FOUND, None);
    };
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(_) => return server_error(),
    };
    bind_device_force(&tx, &target, &rid);
    if tx.commit().is_err() {
        return server_error();
    }
    ok_only()
}

// ---------------------------------------------------------------------------
// 地址簿
// ---------------------------------------------------------------------------

pub async fn addressbooks(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || addressbooks_sync(&state, &ctx)).await
}

fn addressbooks_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method == Method::GET {
        let _ = services::ensure_personal_ab(&conn, &user);
        let books = visible_abs(&conn, &user);
        let (current, size) = page_params(&ctx.query, 20, 200);
        let total = books.len() as i64;
        let start = ((current - 1).saturating_mul(size)).max(0) as usize;
        let cache = JsonCache::load(&conn);
        let perms = member_permissions(&conn, user.id);
        let rows: Vec<Value> = books
            .iter()
            .skip(start)
            .take(size as usize)
            .map(|ab| {
                let mut v = ab_json(&conn, ab, true, Some(&cache));
                v["permission"] = json!(permission_from_map(&user, ab, &perms));
                v
            })
            .collect();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    if ctx.method == Method::POST {
        let data = ctx.dict_body();
        let mut owner = user.clone();
        if user.is_admin && py_truthy(data.get("owner_id")) {
            let oid = data.get("owner_id").and_then(py_int_strict).unwrap_or(-1);
            match models::get_user(&conn, oid) {
                Some(u) => owner = u,
                None => return fail("用户不存在", StatusCode::NOT_FOUND, None),
            }
        }
        let raw_name = match data.get("name") {
            Some(v) if py_truthy(Some(v)) => match or_empty_strict(Some(v)) {
                Ok(s) => s,
                Err(_) => return bad("参数错误"),
            },
            _ => "未命名地址簿".to_string(),
        };
        let name = truncate_chars(&raw_name, 64);
        let note_raw = match or_empty_strict(data.get("note")) {
            Ok(s) => s,
            Err(_) => return bad("参数错误"),
        };
        let note = truncate_chars(&note_raw, 200);
        let rule = match data.get("rule") {
            Some(v) if py_truthy(Some(v)) => match py_int_strict(v) {
                Some(n) => n,
                None => return bad("参数错误"),
            },
            _ => 0,
        }
        .clamp(0, 3);
        match create_shared_ab(&conn, &owner, &name, &note, rule) {
            Ok(ab) => return util::json_ok(json!({ "ok": true, "guid": ab.guid })),
            Err(msg) => return bad(&msg),
        }
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn addressbook_detail(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || addressbook_detail_sync(&state, &ctx, guid)).await
}

fn addressbook_detail_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let level = if ctx.method == Method::GET { 1 } else { 3 };
    let ab = match services::get_addressbook(&conn, &user, &guid, level) {
        Ok(ab) => ab,
        Err(404) => return fail("地址簿不存在", StatusCode::NOT_FOUND, None),
        Err(_) => return fail("无权限", StatusCode::FORBIDDEN, None),
    };
    if ctx.method == Method::GET {
        return util::json_ok(json!({ "addressbook": ab_json(&conn, &ab, true, None) }));
    }
    if ctx.method == Method::PUT {
        let data = ctx.dict_body();
        let mut new_name = ab.name.clone();
        if let Some(v) = data.get("name") {
            let cand = if py_truthy(Some(v)) {
                match or_empty_strict(Some(v)) {
                    Ok(s) => s,
                    Err(_) => return bad("参数错误"),
                }
            } else {
                ab.name.clone()
            };
            new_name = truncate_chars(&cand, 64);
            if ab.is_personal && new_name != ab.name {
                return bad("个人地址簿的名称由客户端固定显示为「我的地址簿」，不能修改；如需自定义名称请新建共享地址簿");
            }
            if new_name != ab.name {
                if let Err(msg) = rename_shared_ab(&conn, &ab, &new_name) {
                    return bad(&msg);
                }
            }
        }
        let mut new_note = ab.note.clone();
        if let Some(v) = data.get("note") {
            match or_empty_strict(Some(v)) {
                Ok(s) => new_note = truncate_chars(&s, 200),
                Err(_) => return bad("参数错误"),
            }
        }
        let mut new_rule = ab.rule;
        if let Some(v) = data.get("rule") {
            let raw = if py_truthy(Some(v)) {
                match py_int_strict(v) {
                    Some(n) => n,
                    None => return bad("参数错误"),
                }
            } else {
                0
            };
            new_rule = raw.clamp(0, 3);
        }
        let t = fmt_dt(&now());
        must!(conn.execute(
            "UPDATE api_addressbook SET name = ?1, note = ?2, rule = ?3, updated_at = ?4 WHERE id = ?5",
            params![new_name, new_note, new_rule, t, ab.id],
        ));
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        if ab.is_personal {
            return bad("个人地址簿不能删除");
        }
        let tx = match conn.unchecked_transaction() {
            Ok(t) => t,
            Err(_) => return server_error(),
        };
        must!(tx.execute(
            "DELETE FROM api_addressbookpeer WHERE ab_id = ?1",
            params![ab.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_addressbooktag WHERE ab_id = ?1",
            params![ab.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_addressbookmember WHERE ab_id = ?1",
            params![ab.id],
        ));
        must!(tx.execute("DELETE FROM api_addressbook WHERE id = ?1", params![ab.id]));
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn ab_peers(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peers_sync(&state, &ctx, guid)).await
}

fn ab_peers_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(ab) = services::ab_by_guid(&conn, &guid) else {
        return fail("地址簿不存在", StatusCode::NOT_FOUND, None);
    };
    let perm = services::effective_permission(&conn, &user, &ab);
    if perm < 1 {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    if ctx.method == Method::GET {
        let (current, size) = page_params(&ctx.query, 20, 200);
        let offset = (current - 1).saturating_mul(size).max(0);
        let pat = like_sql(&ctx.q("keyword"));
        let (total, filtered) = load_ab_peers_page(&conn, ab.id, pat.as_deref(), size, offset);
        // 设备信息只查当前页涉及的 rid（原来每次全表扫描）。
        let page_rids: HashSet<String> = filtered.iter().map(|p| p.rid.clone()).collect();
        let dev_info = crate::api_client::device_info_map(&conn, &user, Some(&page_rids));
        let rows: Vec<Value> = filtered
            .iter()
            .map(|p| ab_peer_json(p, dev_info.get(&p.rid)))
            .collect();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    if perm < 2 {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    let data = ctx.dict_body();
    if ctx.method == Method::POST {
        let rid = {
            let a = or_empty(data.get("id"));
            let b = or_empty(data.get("rid"));
            let pick = if a.is_empty() { b } else { a };
            pick.trim().to_string()
        };
        if rid.is_empty() {
            return bad("缺少设备 ID");
        }
        let alias = truncate_chars(&or_empty(data.get("alias")), 128);
        let username = truncate_chars(&or_empty(data.get("username")), 64);
        let hostname = truncate_chars(&or_empty(data.get("hostname")), 128);
        let platform = truncate_chars(&or_empty(data.get("platform")), 64);
        let tags_val = data.get("tags").cloned().unwrap_or(Value::Null);
        let tags = services::prepare_peer_tags(&conn, ab.id, Some(&tags_val));
        let note = truncate_chars(&or_empty(data.get("note")), 200);
        let password_update: Option<String> = if data.get("password").is_some() && !ab.is_personal {
            let raw = truncate_chars(&or_empty(data.get("password")), 128);
            match state.secrets.encrypt(&raw) {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("加密共享地址簿密码失败：{}", e);
                    return server_error();
                }
            }
        } else {
            None
        };
        let t = fmt_dt(&now());
        let tx = match conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(_) => return server_error(),
        };
        let res = if let Some(enc) = &password_update {
            tx.execute(
                "INSERT INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) VALUES (?1,?2,'',?3,?4,?5,?6,?7,'',?8,?9,?10,?10)
                 ON CONFLICT(ab_id, rid) DO UPDATE SET password=excluded.password, username=excluded.username, hostname=excluded.hostname, platform=excluded.platform, alias=excluded.alias, tags=excluded.tags, note=excluded.note, updated_at=excluded.updated_at",
                params![ab.id, rid, enc, username, hostname, platform, alias, tags, note, t],
            )
        } else {
            tx.execute(
                "INSERT INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) VALUES (?1,?2,'','',?3,?4,?5,?6,'',?7,?8,?9,?9)
                 ON CONFLICT(ab_id, rid) DO UPDATE SET username=excluded.username, hostname=excluded.hostname, platform=excluded.platform, alias=excluded.alias, tags=excluded.tags, note=excluded.note, updated_at=excluded.updated_at",
                params![ab.id, rid, username, hostname, platform, alias, tags, note, t],
            )
        };
        if res.is_err() {
            return server_error();
        }
        if tx
            .execute(
                "UPDATE api_addressbook SET updated_at = ?1 WHERE id = ?2",
                params![t, ab.id],
            )
            .is_err()
        {
            return server_error();
        }
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        let ids: Vec<String> = match data.get("ids") {
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| pystr(Some(v)))
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let tx = match conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(_) => return server_error(),
        };
        for rid in &ids {
            must!(tx.execute(
                "DELETE FROM api_addressbookpeer WHERE ab_id = ?1 AND rid = ?2",
                params![ab.id, rid],
            ));
        }
        must!(tx.execute(
            "UPDATE api_addressbook SET updated_at = ?1 WHERE id = ?2",
            params![fmt_dt(&now()), ab.id],
        ));
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn ab_peer_detail(
    State(state): State<Arc<AppState>>,
    Path((guid, rid)): Path<(String, String)>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peer_detail_sync(&state, &ctx, guid, rid)).await
}

fn ab_peer_detail_sync(state: &AppState, ctx: &Ctx, guid: String, rid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method != Method::PUT {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(404) => return fail("地址簿不存在", StatusCode::NOT_FOUND, None),
        Err(_) => return fail("无权限", StatusCode::FORBIDDEN, None),
    };
    let Some(peer) = load_ab_peer(&conn, ab.id, &rid) else {
        return fail("联系人不存在", StatusCode::NOT_FOUND, None);
    };
    let data = ctx.dict_body();
    let mut alias = peer.alias.clone();
    let mut username = peer.username.clone();
    let mut hostname = peer.hostname.clone();
    let mut platform = peer.platform.clone();
    let mut note = peer.note.clone();
    let mut tags = peer.tags.clone();
    if let Some(v) = data.get("alias") {
        alias = truncate_chars(&or_empty(Some(v)), 128);
    }
    if let Some(v) = data.get("username") {
        username = truncate_chars(&or_empty(Some(v)), 64);
    }
    if let Some(v) = data.get("hostname") {
        hostname = truncate_chars(&or_empty(Some(v)), 128);
    }
    if let Some(v) = data.get("platform") {
        platform = truncate_chars(&or_empty(Some(v)), 64);
    }
    if let Some(v) = data.get("note") {
        note = truncate_chars(&or_empty(Some(v)), 200);
    }
    if let Some(v) = data.get("tags") {
        let val = if py_truthy(Some(v)) {
            v.clone()
        } else {
            Value::Array(vec![])
        };
        tags = services::prepare_peer_tags(&conn, ab.id, Some(&val));
    }
    let t = fmt_dt(&now());
    let tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(_) => return server_error(),
    };
    let r1 = tx.execute(
        "UPDATE api_addressbookpeer SET alias=?1, username=?2, hostname=?3, platform=?4, note=?5, tags=?6, updated_at=?7 WHERE id=?8",
        params![alias, username, hostname, platform, note, tags, t, peer.id],
    );
    let r2 = tx.execute(
        "UPDATE api_addressbook SET updated_at = ?1 WHERE id = ?2",
        params![t, ab.id],
    );
    if r1.is_err() || r2.is_err() || tx.commit().is_err() {
        return server_error();
    }
    ok_only()
}

pub async fn ab_tags(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tags_sync(&state, &ctx, guid)).await
}

fn ab_tags_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(ab) = services::ab_by_guid(&conn, &guid) else {
        return fail("地址簿不存在", StatusCode::NOT_FOUND, None);
    };
    let perm = services::effective_permission(&conn, &user, &ab);
    if perm < 1 {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    if ctx.method == Method::GET {
        let mut tags: Vec<(String, i64)> = Vec::new();
        if let Ok(mut stmt) = conn
            .prepare("SELECT name, color FROM api_addressbooktag WHERE ab_id = ?1 ORDER BY name")
        {
            if let Ok(rows) = stmt.query_map([ab.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                tags.extend(rows.filter_map(|r| r.ok()));
            }
        }
        let (current, size) = page_params(&ctx.query, 20, 200);
        let total = tags.len() as i64;
        let start = ((current - 1).saturating_mul(size)).max(0) as usize;
        let rows: Vec<Value> = tags
            .iter()
            .skip(start)
            .take(size as usize)
            .map(|(name, color)| tag_json(name, *color))
            .collect();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    if perm < 2 {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    let data = ctx.dict_body();
    if ctx.method == Method::POST {
        let name = or_empty(data.get("name")).trim().to_string();
        if name.is_empty() {
            return bad("标签名不能为空");
        }
        let name64 = truncate_chars(&name, 64);
        match services::add_tag(&conn, ab.id, &name64, data.get("color")) {
            Ok(()) => return ok_only(),
            Err((_, msg)) => return bad(&msg),
        }
    }
    if ctx.method == Method::DELETE {
        let names_val = data.get("names").cloned().unwrap_or(Value::Array(vec![]));
        let val = if py_truthy(Some(&names_val)) {
            names_val
        } else {
            Value::Array(vec![])
        };
        services::delete_tags(&conn, ab.id, Some(&val));
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn ab_tag_detail(
    State(state): State<Arc<AppState>>,
    Path((guid, name)): Path<(String, String)>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tag_detail_sync(&state, &ctx, guid, name)).await
}

fn ab_tag_detail_sync(state: &AppState, ctx: &Ctx, guid: String, name: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method != Method::PUT {
        return fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None);
    }
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(404) => return fail("地址簿不存在", StatusCode::NOT_FOUND, None),
        Err(_) => return fail("无权限", StatusCode::FORBIDDEN, None),
    };
    let data = ctx.dict_body();
    let mut current_name = name.clone();
    let new_name_raw = or_empty(data.get("new_name")).trim().to_string();
    if !new_name_raw.is_empty() && new_name_raw != name {
        let new64 = truncate_chars(&new_name_raw, 64);
        match services::rename_tag(&conn, ab.id, &name, &new64) {
            Ok(()) => current_name = new64,
            Err((status, msg)) => {
                let code = if status == 409 { 400 } else { status };
                return fail(&msg, status_code(code), None);
            }
        }
    }
    if data.get("color").is_some() {
        if let Err((status, msg)) =
            services::update_tag_color(&conn, ab.id, &current_name, data.get("color"))
        {
            return fail(&msg, status_code(status), None);
        }
    }
    ok_only()
}

/// 共享地址簿成员管理；需要有效权限为完全控制（owner、管理员，或被授予 permission=3 的成员）。
pub async fn ab_members(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_members_sync(&state, &ctx, guid)).await
}

fn ab_members_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 3) {
        Ok(ab) => ab,
        Err(404) => return fail("地址簿不存在", StatusCode::NOT_FOUND, None),
        Err(_) => return fail("无权限", StatusCode::FORBIDDEN, None),
    };
    if ab.is_personal {
        return bad("个人地址簿不支持成员授权");
    }
    let data = ctx.dict_body();
    if ctx.method == Method::GET {
        let mut members: Vec<Value> = Vec::new();
        let mut member_ids: HashSet<i64> = HashSet::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT m.user_id, u.username, u.display_name, m.permission FROM api_addressbookmember m JOIN api_userprofile u ON u.id = m.user_id WHERE m.ab_id = ?1 ORDER BY m.id",
        ) {
            if let Ok(rows) = stmt.query_map([ab.id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                ))
            }) {
                for (uid, username, display_name, permission) in rows.filter_map(|r| r.ok()) {
                    member_ids.insert(uid);
                    let display = if display_name.is_empty() {
                        username.clone()
                    } else {
                        display_name
                    };
                    members.push(json!({
                        "user_id": uid,
                        "username": username,
                        "display_name": display,
                        "permission": permission,
                    }));
                }
            }
        }
        let all_users = models::list_users(&conn);
        let mut candidates: Vec<&User> = all_users
            .iter()
            .filter(|u| u.is_active && Some(u.id) != ab.owner_id && !member_ids.contains(&u.id))
            .collect();
        candidates.sort_by(|a, b| a.username.cmp(&b.username));
        let users: Vec<Value> = candidates
            .iter()
            .map(|u| {
                let display = if u.display_name.is_empty() {
                    u.username.clone()
                } else {
                    u.display_name.clone()
                };
                json!({ "id": u.id, "username": u.username.clone(), "display_name": display })
            })
            .collect();
        return util::json_ok(json!({ "members": members, "users": users }));
    }
    if ctx.method == Method::POST {
        if ab.rule <= 0 {
            return bad("请先把共享规则设为只读、读写或完全控制");
        }
        let target_id = match data.get("user_id") {
            Some(v) if py_truthy(Some(v)) => match py_int_strict(v) {
                Some(n) => n,
                None => return bad("参数错误"),
            },
            _ => 0,
        };
        let permission = match data.get("permission") {
            Some(v) if py_truthy(Some(v)) => match py_int_strict(v) {
                Some(n) => n.clamp(1, 3),
                None => return bad("参数错误"),
            },
            _ => 1,
        };
        let Some(target) = models::get_user(&conn, target_id) else {
            return fail("用户不存在", StatusCode::NOT_FOUND, None);
        };
        if !target.is_active {
            return fail("用户不存在", StatusCode::NOT_FOUND, None);
        }
        if Some(target.id) == ab.owner_id {
            return bad("所有者默认拥有完全控制权限");
        }
        let t = fmt_dt(&now());
        let res = conn.execute(
            "INSERT INTO api_addressbookmember (permission, created_at, ab_id, user_id) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(ab_id, user_id) DO UPDATE SET permission = excluded.permission",
            params![permission, t, ab.id, target.id],
        );
        if res.is_err() {
            return server_error();
        }
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        let ids: Vec<i64> = match data.get("user_ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(py_int_strict).collect(),
            Some(v) if !py_truthy(Some(v)) => Vec::new(),
            _ => return bad("user_ids 必须是数组"),
        };
        let tx = match conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(_) => return server_error(),
        };
        for uid in &ids {
            if tx
                .execute(
                    "DELETE FROM api_addressbookmember WHERE ab_id = ?1 AND user_id = ?2",
                    params![ab.id, uid],
                )
                .is_err()
            {
                return server_error();
            }
        }
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

// ---------------------------------------------------------------------------
// 设备分组
// ---------------------------------------------------------------------------

pub async fn groups(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || groups_sync(&state, &ctx)).await
}

fn groups_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method == Method::GET {
        let (current, size) = page_params(&ctx.query, 20, 200);
        let offset = (current - 1).saturating_mul(size).max(0);
        let (total, all) = load_groups_page(&conn, &user, size, offset);
        let cache = JsonCache::load(&conn);
        let rows: Vec<Value> = all
            .iter()
            .map(|g| group_json(&conn, g, Some(&cache)))
            .collect();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    if ctx.method == Method::POST {
        let data = ctx.dict_body();
        let name = or_empty(data.get("name")).trim().to_string();
        if name.is_empty() {
            return bad("分组名称不能为空");
        }
        let mut owner_id: Option<i64> = Some(user.id);
        if user.is_admin && py_truthy(data.get("owner_id")) {
            let oid = data.get("owner_id").and_then(py_int_strict).unwrap_or(-1);
            owner_id = models::get_user(&conn, oid).map(|u| u.id);
        }
        let name64 = truncate_chars(&name, 64);
        let note = truncate_chars(&or_empty(data.get("note")), 200);
        match create_group(&conn, owner_id, &name64, &note) {
            Ok(g) => return util::json_ok(json!({ "ok": true, "guid": g.guid })),
            Err(msg) => return bad(&msg),
        }
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn group_detail(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || group_detail_sync(&state, &ctx, guid)).await
}

fn group_detail_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let guid = guid.trim().to_string();
    if guid.is_empty() {
        return fail("分组标识缺失", StatusCode::NOT_FOUND, None);
    }
    let Some(group) = load_group_by_guid(&conn, &guid) else {
        return fail("分组不存在", StatusCode::NOT_FOUND, None);
    };
    if !user.is_admin && group.owner_id != Some(user.id) {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    if ctx.method == Method::GET {
        return util::json_ok(json!({ "group": group_json(&conn, &group, None) }));
    }
    if ctx.method == Method::PUT {
        let data = ctx.dict_body();
        let mut name = group.name.clone();
        let mut note = group.note.clone();
        if let Some(v) = data.get("name") {
            let n = or_empty(Some(v)).trim().to_string();
            if n.is_empty() {
                return bad("分组名称不能为空");
            }
            let n64 = truncate_chars(&n, 64);
            if n64 != group.name {
                if let Err(msg) = rename_group(&conn, &group, &n64) {
                    return bad(&msg);
                }
                name = n64;
            }
        }
        if let Some(v) = data.get("note") {
            note = truncate_chars(&or_empty(Some(v)), 200);
        }
        must!(conn.execute(
            "UPDATE api_devicegroup SET name = ?1, note = ?2, updated_at = ?3 WHERE id = ?4",
            params![name, note, fmt_dt(&now()), group.id],
        ));
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        let tx = match conn.unchecked_transaction() {
            Ok(t) => t,
            Err(_) => return server_error(),
        };
        must!(tx.execute(
            "DELETE FROM api_devicegrouppeer WHERE group_id = ?1",
            params![group.id],
        ));
        must!(tx.execute(
            "DELETE FROM api_devicegroup WHERE id = ?1",
            params![group.id],
        ));
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

pub async fn group_members(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || group_members_sync(&state, &ctx, guid)).await
}

fn group_members_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let guid = guid.trim().to_string();
    if guid.is_empty() {
        return fail("分组标识缺失", StatusCode::NOT_FOUND, None);
    }
    let Some(group) = load_group_by_guid(&conn, &guid) else {
        return fail("分组不存在", StatusCode::NOT_FOUND, None);
    };
    if !user.is_admin && group.owner_id != Some(user.id) {
        return fail("无权限", StatusCode::FORBIDDEN, None);
    }
    if ctx.method == Method::GET {
        let mut members: Vec<String> = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT rid FROM api_devicegrouppeer WHERE group_id = ?1 ORDER BY id")
        {
            if let Ok(rows) = stmt.query_map([group.id], |r| r.get::<_, String>(0)) {
                members.extend(rows.filter_map(|r| r.ok()));
            }
        }
        let rids: HashSet<String> = members.iter().cloned().collect();
        let mut peer_map: HashMap<String, (String, String)> = HashMap::new();
        if !rids.is_empty() {
            let ab_ids: HashSet<i64> = services::accessible_abs(&conn, &user).into_iter().collect();
            // 只查这些成员 rid 的联系人行，不再把整张 api_addressbookpeer 读进内存。
            let rid_list: Vec<String> = rids.iter().cloned().collect();
            let placeholders = (0..rid_list.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT ab_id, rid, alias, hostname FROM api_addressbookpeer WHERE rid IN ({}) ORDER BY id",
                placeholders
            );
            let binds: Vec<&dyn rusqlite::ToSql> =
                rid_list.iter().map(|r| r as &dyn rusqlite::ToSql).collect();
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(binds.as_slice(), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ))
                }) {
                    for (ab_id, rid, alias, hostname) in rows.filter_map(|r| r.ok()) {
                        if ab_ids.contains(&ab_id)
                            && rids.contains(&rid)
                            && !peer_map.contains_key(&rid)
                        {
                            peer_map.insert(rid, (alias, hostname));
                        }
                    }
                }
            }
        }
        let rows: Vec<Value> = members
            .iter()
            .map(|rid| {
                let (alias, hostname) = peer_map
                    .get(rid)
                    .cloned()
                    .unwrap_or((String::new(), String::new()));
                json!({ "rid": rid.clone(), "alias": alias, "hostname": hostname })
            })
            .collect();
        let total = rows.len();
        return util::json_ok(json!({ "total": total, "list": rows }));
    }
    let data = ctx.dict_body();
    if ctx.method == Method::POST {
        let rids: Vec<String> = match data.get("rids") {
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| pystr(Some(v)).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        if let Some(allowed) = visible_rids(&conn, &user) {
            if rids.iter().any(|r| !allowed.contains(r)) {
                return fail("设备不在可见范围", StatusCode::FORBIDDEN, None);
            }
        }
        let t = fmt_dt(&now());
        let Ok(tx) = conn.unchecked_transaction() else {
            return server_error();
        };
        for rid in &rids {
            must!(tx.execute(
                "INSERT OR IGNORE INTO api_devicegrouppeer (rid, created_at, group_id) VALUES (?1, ?2, ?3)",
                params![rid, t, group.id],
            ));
        }
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    if ctx.method == Method::DELETE {
        let rids: Vec<String> = match data.get("rids") {
            Some(Value::Array(a)) => a.iter().map(|v| pystr(Some(v))).collect(),
            _ => Vec::new(),
        };
        let Ok(tx) = conn.unchecked_transaction() else {
            return server_error();
        };
        for rid in &rids {
            must!(tx.execute(
                "DELETE FROM api_devicegrouppeer WHERE group_id = ?1 AND rid = ?2",
                params![group.id, rid],
            ));
        }
        if tx.commit().is_err() {
            return server_error();
        }
        return ok_only();
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

// ---------------------------------------------------------------------------
// 日志
// ---------------------------------------------------------------------------

struct ConnLogRow {
    id: i64,
    from_ip: String,
    from_id: String,
    rid: String,
    conn_start: Option<String>,
    conn_end: Option<String>,
    note: String,
}

struct AbPeerBrief {
    ab_id: i64,
    alias: String,
    note: String,
    hostname: String,
}

pub async fn conn_logs(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || conn_logs_sync(&state, &ctx)).await
}

fn conn_logs_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let own_rids = my_rids(&conn, &user);
    let start_dt = parse_query_date(ctx.q("start").trim(), false);
    let end_dt = parse_query_date(ctx.q("end").trim(), true);
    // 过滤与分页下推到 SQL（对齐 Python 的 queryset filter/count/切片）。
    let (current, size) = page_params(&ctx.query, 20, 200);
    let offset = (current - 1).saturating_mul(size).max(0);
    let mut wheres: Vec<String> = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(own) = &own_rids {
        if own.is_empty() {
            wheres.push("0".to_string());
        } else {
            let mut rids_sorted: Vec<&String> = own.iter().collect();
            rids_sorted.sort();
            let marks = vec!["?"; rids_sorted.len()].join(",");
            wheres.push(format!("(rid IN ({marks}) OR from_id IN ({marks}))"));
            for r in &rids_sorted {
                binds.push((*r).clone().into());
            }
            for r in &rids_sorted {
                binds.push((*r).clone().into());
            }
        }
    }
    if let Some(p) = like_sql(&ctx.q("keyword")) {
        wheres.push(
            "(from_ip LIKE ? ESCAPE '\\' OR from_id LIKE ? ESCAPE '\\' OR rid LIKE ? ESCAPE '\\' OR note LIKE ? ESCAPE '\\')".to_string(),
        );
        for _ in 0..4 {
            binds.push(p.clone().into());
        }
    }
    if let Some(sd) = &start_dt {
        wheres.push("conn_start >= ?".to_string());
        binds.push(dt_param(sd).into());
    }
    if let Some(ed) = &end_dt {
        wheres.push("conn_start <= ?".to_string());
        binds.push(dt_param(ed).into());
    }
    let where_sql = if wheres.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", wheres.join(" AND "))
    };
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM api_connlog {where_sql}"),
            rusqlite::params_from_iter(binds.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut logs: Vec<ConnLogRow> = Vec::new();
    let sql = format!(
        "SELECT id, from_ip, from_id, rid, conn_start, conn_end, note FROM api_connlog {where_sql} ORDER BY conn_start DESC LIMIT ? OFFSET ?"
    );
    let mut page_binds = binds.clone();
    page_binds.push(size.into());
    page_binds.push(offset.into());
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(page_binds.iter()), |r| {
            Ok(ConnLogRow {
                id: r.get(0)?,
                from_ip: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                from_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                rid: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                conn_start: r.get(4)?,
                conn_end: r.get(5)?,
                note: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            })
        }) {
            logs.extend(rows.filter_map(|r| r.ok()));
        }
    }
    let page: Vec<&ConnLogRow> = logs.iter().collect();
    let mut rids: HashSet<String> = HashSet::new();
    for log in &page {
        if !log.from_id.is_empty() {
            rids.insert(log.from_id.clone());
        }
        if !log.rid.is_empty() {
            rids.insert(log.rid.clone());
        }
    }
    let mut devices: HashMap<String, String> = HashMap::new();
    if !rids.is_empty() {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT rid, hostname FROM api_rustdesdevice WHERE id = (SELECT d2.id FROM api_rustdesdevice d2 WHERE d2.rid = api_rustdesdevice.rid ORDER BY d2.update_time DESC, d2.id DESC LIMIT 1)",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default()))
            }) {
                for (rid, hostname) in rows.filter_map(|r| r.ok()) {
                    if rids.contains(&rid) {
                        devices.insert(rid, hostname);
                    }
                }
            }
        }
    }
    let mut ab_rows: Vec<(i64, Option<i64>, bool)> = visible_abs(&conn, &user)
        .iter()
        .map(|ab| (ab.id, ab.owner_id, ab.is_personal))
        .collect();
    ab_rows.sort_by_key(|(_, owner_id, is_personal)| {
        if *owner_id == Some(user.id) && *is_personal {
            0
        } else if *owner_id == Some(user.id) {
            1
        } else {
            2
        }
    });
    let mut ab_rank: HashMap<i64, usize> = HashMap::new();
    for (idx, (id, _, _)) in ab_rows.iter().enumerate() {
        ab_rank.insert(*id, idx);
    }
    let mut ab_peers: HashMap<String, Vec<AbPeerBrief>> = HashMap::new();
    if !ab_rank.is_empty() && !rids.is_empty() {
        let ab_ids: HashSet<i64> = ab_rank.keys().cloned().collect();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT ab_id, rid, alias, note, hostname FROM api_addressbookpeer ORDER BY id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            }) {
                for (ab_id, rid, alias, note, hostname) in rows.filter_map(|r| r.ok()) {
                    if ab_ids.contains(&ab_id) && rids.contains(&rid) {
                        ab_peers.entry(rid).or_default().push(AbPeerBrief {
                            ab_id,
                            alias,
                            note,
                            hostname,
                        });
                    }
                }
            }
        }
        for peers in ab_peers.values_mut() {
            peers.sort_by_key(|p| ab_rank.get(&p.ab_id).cloned().unwrap_or(ab_rank.len()));
        }
    }
    let mut legacy_peers: HashMap<String, (String, String)> = HashMap::new();
    if !rids.is_empty() {
        if let Ok(mut stmt) = conn.prepare("SELECT rid, alias, hostname FROM api_rustdeskpeer") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) {
                for (rid, alias, hostname) in rows.filter_map(|r| r.ok()) {
                    if rids.contains(&rid) {
                        legacy_peers.insert(rid, (alias, hostname));
                    }
                }
            }
        }
    }
    let allowed = |rid: &str| -> bool {
        !rid.is_empty()
            && match &own_rids {
                None => true,
                Some(own) => own.contains(rid),
            }
    };
    let alias_for = |rid: &str| -> String {
        if !allowed(rid) {
            return String::new();
        }
        if let Some(peers) = ab_peers.get(rid) {
            for p in peers {
                if !p.alias.is_empty() {
                    return p.alias.clone();
                }
            }
        }
        legacy_peers
            .get(rid)
            .map(|(alias, _)| alias.clone())
            .unwrap_or_default()
    };
    let hostname_for = |rid: &str| -> String {
        if !allowed(rid) {
            return String::new();
        }
        if let Some(h) = devices.get(rid) {
            if !h.is_empty() {
                return h.clone();
            }
        }
        if let Some(peers) = ab_peers.get(rid) {
            for p in peers {
                if !p.hostname.is_empty() {
                    return p.hostname.clone();
                }
            }
        }
        legacy_peers
            .get(rid)
            .map(|(_, hostname)| hostname.clone())
            .unwrap_or_default()
    };
    let remark_for = |rid: &str| -> String {
        if !allowed(rid) {
            return String::new();
        }
        if let Some(peers) = ab_peers.get(rid) {
            for p in peers {
                if !p.note.is_empty() {
                    return p.note.clone();
                }
            }
        }
        String::new()
    };
    let list: Vec<Value> = page
        .iter()
        .map(|log| {
            json!({
                "id": log.id,
                "from_ip": log.from_ip.clone(),
                "from_id": log.from_id.clone(),
                "from_hostname": hostname_for(&log.from_id),
                "from_alias": alias_for(&log.from_id),
                "from_remark": remark_for(&log.from_id),
                "rid": log.rid.clone(),
                "hostname": hostname_for(&log.rid),
                "alias": alias_for(&log.rid),
                "remark": remark_for(&log.rid),
                "conn_start": fmt_time(log.conn_start.as_deref()),
                "conn_end": fmt_time(log.conn_end.as_deref()),
                "duration": duration_text(log.conn_start.as_deref(), log.conn_end.as_deref()),
                "note": log.note.clone(),
            })
        })
        .collect();
    util::json_ok(json!({ "total": total, "list": list }))
}

struct FileLogRow {
    id: i64,
    file: String,
    remote_id: String,
    user_id: String,
    user_ip: String,
    filesize: String,
    direction: i64,
    logged_at: Option<String>,
}

pub async fn file_logs(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || file_logs_sync(&state, &ctx)).await
}

fn file_logs_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let rids = my_rids(&conn, &user);
    // 过滤与分页下推到 SQL（对齐 Python 的 queryset filter/count/切片）。
    let (current, size) = page_params(&ctx.query, 20, 200);
    let offset = (current - 1).saturating_mul(size).max(0);
    let mut wheres: Vec<String> = Vec::new();
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(own) = &rids {
        if own.is_empty() {
            wheres.push("0".to_string());
        } else {
            let mut rids_sorted: Vec<&String> = own.iter().collect();
            rids_sorted.sort();
            let marks = vec!["?"; rids_sorted.len()].join(",");
            wheres.push(format!("(remote_id IN ({marks}) OR user_id IN ({marks}))"));
            for r in &rids_sorted {
                binds.push((*r).clone().into());
            }
            for r in &rids_sorted {
                binds.push((*r).clone().into());
            }
        }
    }
    if let Some(p) = like_sql(&ctx.q("keyword")) {
        wheres.push(
            "(file LIKE ? ESCAPE '\\' OR remote_id LIKE ? ESCAPE '\\' OR user_ip LIKE ? ESCAPE '\\')".to_string(),
        );
        for _ in 0..3 {
            binds.push(p.clone().into());
        }
    }
    let where_sql = if wheres.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", wheres.join(" AND "))
    };
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM api_filelog {where_sql}"),
            rusqlite::params_from_iter(binds.iter()),
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut all: Vec<FileLogRow> = Vec::new();
    let sql = format!(
        "SELECT id, file, remote_id, user_id, user_ip, filesize, direction, logged_at FROM api_filelog {where_sql} ORDER BY logged_at DESC LIMIT ? OFFSET ?"
    );
    let mut page_binds = binds.clone();
    page_binds.push(size.into());
    page_binds.push(offset.into());
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(page_binds.iter()), |r| {
            Ok(FileLogRow {
                id: r.get(0)?,
                file: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                remote_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                user_id: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                user_ip: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                filesize: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                direction: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                logged_at: r.get(7)?,
            })
        }) {
            all.extend(rows.filter_map(|r| r.ok()));
        }
    }
    let list: Vec<Value> = all
        .iter()
        .map(|log| {
            json!({
                "id": log.id,
                "file": log.file.clone(),
                "remote_id": log.remote_id.clone(),
                "user_id": log.user_id.clone(),
                "user_ip": log.user_ip.clone(),
                "filesize": log.filesize.clone(),
                "direction": log.direction,
                "logged_at": fmt_time(log.logged_at.as_deref()),
            })
        })
        .collect();
    util::json_ok(json!({ "total": total, "list": list }))
}

// ---------------------------------------------------------------------------
// 概览
// ---------------------------------------------------------------------------

pub async fn stats(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || stats_sync(&state, &ctx)).await
}

fn stats_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let rids = my_rids(&conn, &user);
    let online_secs = state.cfg.device_online_seconds;
    let today = now().date().midnight();
    // 概览计数全部下推到 SQL（原来是全表读入后在 Rust 里过滤计数）。
    let latest = "d.id = (SELECT d2.id FROM api_rustdesdevice d2 WHERE d2.rid = d.rid ORDER BY d2.update_time DESC, d2.id DESC LIMIT 1)";
    let threshold = dt_param(&(now() - Duration::seconds(online_secs)));
    let mut device_total = 0i64;
    let mut device_online = 0i64;
    match &rids {
        None => {
            device_total = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM api_rustdesdevice d WHERE {latest}"),
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            device_online = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM api_rustdesdevice d WHERE {latest} AND d.update_time >= ?1"
                    ),
                    [&threshold],
                    |r| r.get(0),
                )
                .unwrap_or(0);
        }
        Some(own) if !own.is_empty() => {
            let mut v: Vec<&String> = own.iter().collect();
            v.sort();
            let marks = vec!["?"; v.len()].join(",");
            let mut binds: Vec<rusqlite::types::Value> =
                v.iter().map(|s| (*s).clone().into()).collect();
            device_total = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM api_rustdesdevice d WHERE {latest} AND d.rid IN ({marks})"
                    ),
                    rusqlite::params_from_iter(binds.iter()),
                    |r| r.get(0),
                )
                .unwrap_or(0);
            binds.push(threshold.clone().into());
            device_online = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM api_rustdesdevice d WHERE {latest} AND d.rid IN ({marks}) AND d.update_time >= ?"
                    ),
                    rusqlite::params_from_iter(binds.iter()),
                    |r| r.get(0),
                )
                .unwrap_or(0);
        }
        Some(_) => {}
    }
    let today_param = dt_param(&today);
    let count_logs = |table: &str, time_col: &str, r1: &str, r2: &str| -> i64 {
        match &rids {
            None => conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE {time_col} >= ?1"),
                    [&today_param],
                    |r| r.get(0),
                )
                .unwrap_or(0),
            Some(own) if own.is_empty() => 0,
            Some(own) => {
                let mut v: Vec<&String> = own.iter().collect();
                v.sort();
                let marks = vec!["?"; v.len()].join(",");
                let mut binds: Vec<rusqlite::types::Value> = vec![today_param.clone().into()];
                for _ in 0..2 {
                    for s in &v {
                        binds.push((*s).clone().into());
                    }
                }
                conn.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM {table} WHERE {time_col} >= ? AND ({r1} IN ({marks}) OR {r2} IN ({marks}))"
                    ),
                    rusqlite::params_from_iter(binds.iter()),
                    |r| r.get(0),
                )
                .unwrap_or(0)
            }
        }
    };
    let conn_today = count_logs("api_connlog", "conn_start", "rid", "from_id");
    let file_today = count_logs("api_filelog", "logged_at", "remote_id", "user_id");
    let (ab_total, ab_peers): (i64, i64) = if user.is_admin {
        let total = conn
            .query_row("SELECT COUNT(*) FROM api_addressbook", [], |r| r.get(0))
            .unwrap_or(0);
        let peers = conn
            .query_row(
                "SELECT COUNT(*) FROM api_addressbookpeer WHERE ab_id IN (SELECT id FROM api_addressbook)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (total, peers)
    } else {
        let vis = "a.id IN (SELECT a2.id FROM api_addressbook a2 LEFT JOIN api_addressbookmember m ON m.ab_id=a2.id AND m.user_id=?2 WHERE a2.owner_id=?1 OR (m.id IS NOT NULL AND a2.rule>0))";
        let total = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM api_addressbook a WHERE {vis}"),
                params![user.id, user.id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let peers = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM api_addressbookpeer WHERE ab_id IN (SELECT a.id FROM api_addressbook a WHERE {vis})"),
                params![user.id, user.id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (total, peers)
    };
    let (users_total, users_active) = if user.is_admin {
        let total = models::count_users(&conn);
        let active: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM api_userprofile WHERE is_active = 1",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (total, active)
    } else {
        (1, 1)
    };
    util::json_ok(json!({
        "devices": { "total": device_total, "online": device_online },
        "users": { "total": users_total, "active": users_active },
        "addressbooks": { "total": ab_total, "peers": ab_peers },
        "logs": { "conn_today": conn_today, "file_today": file_today },
    }))
}

// ---------------------------------------------------------------------------
// 系统设置
// ---------------------------------------------------------------------------

pub async fn console_settings(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || console_settings_sync(&state, &ctx)).await
}

fn console_settings_sync(state: &AppState, ctx: &Ctx) -> Response {
    let session = match csrf_guard(state, ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (_s, user) = match login_guard(&conn, ctx, session) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if ctx.method == Method::GET {
        let mut data = Map::new();
        data.insert("ok".to_string(), Value::Bool(true));
        data.insert(
            "allow_registration".to_string(),
            Value::Bool(allow_registration(&conn, state)),
        );
        data.insert("is_admin".to_string(), Value::Bool(user.is_admin));
        if user.is_admin {
            data.insert("oidc".to_string(), oidc_settings_payload(state, &conn, ctx));
        }
        return util::json_ok(Value::Object(data));
    }
    if ctx.method == Method::PUT || ctx.method == Method::POST {
        if !user.is_admin {
            return fail("需要管理员权限", StatusCode::FORBIDDEN, None);
        }
        let data = ctx.dict_body();
        let mut changed = false;
        if data.get("allow_registration").is_some() {
            match data.get("allow_registration") {
                Some(Value::Bool(b)) => {
                    if let Err(e) = set_setting(
                        &conn,
                        state,
                        "allow_registration",
                        if *b { "1" } else { "0" },
                    ) {
                        eprintln!("保存系统设置失败：{}", e);
                        return server_error();
                    }
                    changed = true;
                }
                _ => return bad("allow_registration 必须是布尔值"),
            }
        }
        if let Some(oidc_val) = data.get("oidc") {
            if !oidc_val.is_null() {
                let Some(oidc_obj) = oidc_val.as_object() else {
                    return bad("oidc 必须是对象");
                };
                if oidc_obj.contains_key("providers") {
                    let providers = oidc_obj.get("providers");
                    if let Err(msg) = save_oauth_providers(&conn, state, providers) {
                        if let Some(detail) = msg.strip_prefix(INTERNAL_ERROR_PREFIX) {
                            eprintln!("保存登录方式失败：{}", detail);
                            return server_error();
                        }
                        return bad(&msg);
                    }
                    changed = true;
                } else {
                    if let Some(v) = oidc_obj.get("issuer") {
                        let issuer =
                            truncate_chars(or_empty(Some(v)).trim().trim_end_matches('/'), 255);
                        if !issuer.is_empty() {
                            if let Err(e) = validate_oidc_url(&issuer, state.cfg.debug) {
                                return bad(&format!("OIDC issuer 非法：{}", e));
                            }
                        }
                        if let Err(e) = set_setting(&conn, state, "oidc_issuer", &issuer) {
                            eprintln!("保存系统设置失败：{}", e);
                            return server_error();
                        }
                    }
                    if let Some(v) = oidc_obj.get("client_id") {
                        let cid = truncate_chars(or_empty(Some(v)).trim(), 255);
                        if let Err(e) = set_setting(&conn, state, "oidc_client_id", &cid) {
                            eprintln!("保存系统设置失败：{}", e);
                            return server_error();
                        }
                    }
                    if let Some(v) = oidc_obj.get("client_secret") {
                        let secret = truncate_chars(or_empty(Some(v)).trim(), 255);
                        if !secret.is_empty() {
                            if let Err(e) = set_setting(&conn, state, "oidc_client_secret", &secret)
                            {
                                eprintln!("保存系统设置失败：{}", e);
                                return server_error();
                            }
                        }
                    }
                    if py_truthy(oidc_obj.get("clear_secret")) {
                        if let Err(e) = set_setting(&conn, state, "oidc_client_secret", "") {
                            eprintln!("保存系统设置失败：{}", e);
                            return server_error();
                        }
                    }
                    if let Some(v) = oidc_obj.get("label") {
                        let label = truncate_chars(or_empty(Some(v)).trim(), 32);
                        if let Err(e) = set_setting(&conn, state, "oidc_label", &label) {
                            eprintln!("保存系统设置失败：{}", e);
                            return server_error();
                        }
                    }
                    changed = true;
                }
            }
        }
        if !changed {
            return bad("没有可更新的设置");
        }
        return util::json_ok(json!({
            "ok": true,
            "allow_registration": allow_registration(&conn, state),
            "oidc": oidc_settings_payload(state, &conn, ctx),
        }));
    }
    fail("请求方式错误", StatusCode::METHOD_NOT_ALLOWED, None)
}

// ---------------------------------------------------------------------------
// 路由挂载
// ---------------------------------------------------------------------------

/// 把 api/urls.py 中所有 console/* 路由挂到 r 上（同时注册带/不带尾斜杠两种路径）。
pub fn mount(r: &mut axum::Router<Arc<AppState>>, state: &Arc<AppState>) {
    use axum::routing::any;
    let mut router = std::mem::replace(r, axum::Router::new());
    macro_rules! route {
        ($path:expr, $handler:expr) => {{
            router = router
                .route($path, any($handler))
                .route(concat!($path, "/"), any($handler));
        }};
    }
    route!("/api/console/setup", setup);
    route!("/api/console/register", register);
    route!("/api/console/login-options", console_login_options);
    route!("/api/console/login", console_login);
    route!("/api/console/logout", console_logout);
    route!("/api/console/me/password", console_password);
    route!("/api/console/me", console_me);
    route!("/api/console/stats", stats);
    route!("/api/console/settings", console_settings);
    route!("/api/console/version", console_version);
    route!("/api/console/users", users);
    route!("/api/console/users/{uid}", user_detail);
    route!("/api/console/devices", devices);
    route!("/api/console/devices/{rid}/owner", device_owner);
    route!("/api/console/addressbooks", addressbooks);
    route!("/api/console/addressbooks/{guid}", addressbook_detail);
    route!("/api/console/addressbooks/{guid}/peers", ab_peers);
    route!(
        "/api/console/addressbooks/{guid}/peers/{rid}",
        ab_peer_detail
    );
    route!("/api/console/addressbooks/{guid}/tags", ab_tags);
    route!(
        "/api/console/addressbooks/{guid}/tags/{name}",
        ab_tag_detail
    );
    route!("/api/console/addressbooks/{guid}/members", ab_members);
    route!("/api/console/groups", groups);
    route!("/api/console/groups/{guid}", group_detail);
    route!("/api/console/groups/{guid}/members", group_members);
    route!("/api/console/logs/conn", conn_logs);
    route!("/api/console/logs/file", file_logs);
    // 对全部控制台接口统一补发 csrftoken Cookie（原 Python 版由 CsrfViewMiddleware 在每个响应上补）。
    router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        csrf_cookie_layer,
    ));
    *r = router;
}

/// 安全方法的响应若缺少或不匹配 csrftoken Cookie，则补发当前会话的 CSRF 令牌。
/// 迁移过来的会话（Cookie 里还是原 Python 版的掩码令牌）因此能在首次 GET 后自动对齐。
async fn csrf_cookie_layer(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let method = req.method().clone();
    let headers = req.headers().clone();
    let resp = next.run(req).await;
    if method != Method::GET && method != Method::HEAD {
        return resp;
    }
    let already = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.starts_with("csrftoken="));
    if already {
        return resp;
    }
    let jar = auth::cookies(&headers);
    let existing = jar.get("csrftoken").cloned().unwrap_or_default();
    let session = auth::session_from_headers(&state, &headers);
    match &session {
        Some(s) if existing == s.csrf_token && !existing.is_empty() => return resp,
        None if !existing.is_empty() => return resp,
        _ => {}
    }
    let token = match session {
        Some(s) => s.csrf_token,
        None => crypto::generate_token(),
    };
    add_cookie(resp, &csrf_cookie_value(&state, &token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_sql_escapes_and_matches_sqlite_like_semantics() {
        assert!(like_sql("   ").is_none());
        assert_eq!(like_sql(" Abc ").unwrap(), "%Abc%");
        assert_eq!(like_sql("100%_\\x").unwrap(), "%100\\%\\_\\\\x%");
        let conn = Connection::open_in_memory().unwrap();
        let hit = |hay: &str, pattern: &str| -> bool {
            conn.query_row(
                "SELECT ?1 LIKE ?2 ESCAPE '\\'",
                params![hay, pattern],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
                != 0
        };
        let p = like_sql("Abc").unwrap();
        assert!(hit("xxabcxx", &p));
        assert!(hit("ABC", &p));
        assert!(!hit("abd", &p));
        // SQLite 的 LIKE 把模式当 C 字符串：遇 NUL 截断，'%a\0z%' 退化成 '%a'（后缀匹配）。
        let p = like_sql("a\0z").unwrap();
        assert!(hit("x-a", &p));
        assert!(!hit("abc", &p));
        // NUL 在最前 → 模式只剩 '%' → 命中所有行。
        let p = like_sql("\0").unwrap();
        assert!(hit("any", &p));
        // % 与 _ 在 Django 会被转义成字面量。
        let p = like_sql("100%\0x").unwrap();
        assert!(hit("a100%", &p));
        assert!(!hit("a1000", &p));
    }
}
