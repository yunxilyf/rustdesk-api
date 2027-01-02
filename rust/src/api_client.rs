//! RustDesk 客户端 API、网页远控接口（对应 api/views_api.py、api/views_pro.py、api/webclient.py）。

use crate::auth::{self, authenticate_client, ClientToken, Session, WEB_TOKEN_UUID};
use crate::config::APP_VERSION;
use crate::console_api;
use crate::crypto::{constant_time_eq, sha256_hex};
use crate::models::{self, platform_from_os, User};
use crate::req::{get_or_empty, get_s, into_ctx, pystr, Ctx};
use crate::services::{self, Ab};
use crate::state::AppState;
use crate::tag_colors::normalize_color;
use crate::throttle;
use crate::util::{self, fmt_dt, now, truncate_chars};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use time::Duration;

pub fn bad(msg: &str) -> Response {
    util::json_response(StatusCode::BAD_REQUEST, json!({ "error": msg }))
}

pub fn bad_status(status: StatusCode, msg: &str) -> Response {
    util::json_response(status, json!({ "error": msg }))
}

pub fn unauthorized() -> Response {
    util::json_response(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "未登录或登录已过期" }),
    )
}

fn server_error() -> Response {
    util::json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "服务暂不可用" }),
    )
}

fn with_header(mut resp: Response, name: &'static str, value: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(value) {
        resp.headers_mut().insert(name, v);
    }
    resp
}

fn js_response(status: StatusCode, body: &str) -> Response {
    let mut resp = util::text_response(status, body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/javascript; charset=utf-8"),
    );
    resp
}

fn redirect(location: &str) -> Response {
    let mut resp = util::empty_response(StatusCode::FOUND);
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/"));
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

/// json.loads(request.body.decode() or "{}")：空体视为 {}；非法 JSON 返回 None。
fn parse_json_body(ctx: &Ctx) -> Option<Value> {
    // 非 UTF-8 与 Python 的 request.body.decode() 一样判为解析失败。
    let text = std::str::from_utf8(&ctx.body).ok()?;
    // Python 侧是 json.loads(request.body.decode() or "{}")：只有空串才当 {}，
    // 纯空白是真值，json.loads 会抛错 → 400 请求体不是合法的 JSON。
    if text.is_empty() {
        return Some(json!({}));
    }
    serde_json::from_str::<Value>(text).ok()
}

fn rate_limited(state: &AppState, scope: &str, ip: &str, limit: i64, window: i64) -> bool {
    if limit <= 0 {
        return false;
    }
    if throttle::too_many(state, scope, ip, limit, window, "") {
        return true;
    }
    throttle::hit(state, scope, ip, window, "");
    false
}

// ---------------------------------------------------------------------------
// 设备归属与设备信息
// ---------------------------------------------------------------------------

pub fn device_is_assigned(conn: &Connection, rid: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM api_rustdeskpeer WHERE rid = ?1 LIMIT 1",
        params![rid],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

pub fn can_manage_device(conn: &Connection, user: &User, rid: &str) -> bool {
    if user.is_admin {
        return true;
    }
    let uid = user.id.to_string();
    conn.query_row(
        "SELECT 1 FROM api_rustdeskpeer WHERE uid = ?1 AND rid = ?2 LIMIT 1",
        params![uid, rid],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

/// views_pro.bind_device：把设备 rid 挂到 user 名下（RustDeskPeer + 个人地址簿联系人）。
pub fn bind_device(conn: &Connection, user: &User, rid: &str, force: bool, uuid: &str) -> bool {
    if rid.is_empty() {
        return false;
    }
    if force {
        let _ = conn.execute("DELETE FROM api_rustdeskpeer WHERE rid = ?1", params![rid]);
        let _ = conn.execute("DELETE FROM api_rustdesktoken WHERE rid = ?1", params![rid]);
    } else if device_is_assigned(conn, rid) {
        return false;
    }
    let device = models::latest_device(conn, rid);
    if !force {
        match &device {
            None => return false,
            Some(d) => {
                if uuid.is_empty() || d.uuid != uuid {
                    return false;
                }
            }
        }
    }
    let base_name = device
        .as_ref()
        .map(|d| d.username.clone())
        .unwrap_or_default();
    let raw_name = if base_name.is_empty() {
        user.username.clone()
    } else {
        base_name
    };
    let uname = truncate_chars(&raw_name, 20);
    let host = truncate_chars(
        &device
            .as_ref()
            .map(|d| d.hostname.clone())
            .unwrap_or_default(),
        30,
    );
    let uid = user.id.to_string();
    if conn
        .execute(
            "INSERT INTO api_rustdeskpeer (uid, rid, username, hostname, alias, platform, tags, rhash) VALUES (?1, ?2, ?3, ?4, '', '', '', '')",
            params![uid, rid, uname, host],
        )
        .is_err()
    {
        return false;
    }
    if let Some(ab) = services::ensure_personal_ab(conn, user) {
        let t = fmt_dt(&now());
        let _ = conn.execute(
            "INSERT OR IGNORE INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) VALUES (?1, ?2, '', '', ?3, ?4, '', '', '', '', '', ?5, ?5)",
            params![ab.id, rid, uname, host, t],
        );
    }
    true
}

#[derive(Clone, Default)]
pub struct DevInfo {
    pub platform: String,
    pub hostname: String,
    pub username: String,
}

/// views_pro._device_info_map：rid -> 最近一次 sysinfo 上报的 platform/hostname/username。
pub fn device_info_map(
    conn: &Connection,
    user: &User,
    rids: Option<&HashSet<String>>,
) -> HashMap<String, DevInfo> {
    let mut out: HashMap<String, DevInfo> = HashMap::new();
    let owned: Option<HashSet<String>> = if user.is_admin {
        None
    } else {
        Some(models::owned_rids(conn, user.id).into_iter().collect())
    };
    // rid 过滤下推到 SQL，避免为几个 rid 全表扫描设备表。
    let mut sql = String::from("SELECT rid, os, hostname, username FROM api_rustdesdevice");
    let mut binds: Vec<String> = Vec::new();
    if let Some(wanted) = rids {
        if wanted.is_empty() {
            return out;
        }
        let mut v: Vec<&String> = wanted.iter().collect();
        v.sort();
        let marks = vec!["?"; v.len()].join(",");
        sql.push_str(&format!(" WHERE rid IN ({marks})"));
        for r in v {
            binds.push(r.clone());
        }
    }
    sql.push_str(" ORDER BY rid, update_time DESC, id DESC");
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        ))
    });
    if let Ok(iter) = rows {
        for (rid, os, hostname, username) in iter.filter_map(|r| r.ok()) {
            if out.contains_key(&rid) {
                continue;
            }
            if let Some(owned) = &owned {
                if !owned.contains(&rid) {
                    continue;
                }
            }
            if let Some(wanted) = rids {
                if !wanted.contains(&rid) {
                    continue;
                }
            }
            out.insert(
                rid.clone(),
                DevInfo {
                    platform: platform_from_os(&os),
                    hostname,
                    username,
                },
            );
        }
    }
    out
}

/// views_pro._device_group_names：rid -> 分组名（仅本人拥有的分组）。
pub fn device_group_names(
    conn: &Connection,
    user: &User,
    rids: Option<&HashSet<String>>,
) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut stmt = match conn.prepare(
        "SELECT p.rid, g.name FROM api_devicegrouppeer p JOIN api_devicegroup g ON g.id = p.group_id WHERE g.owner_id = ?1 ORDER BY p.id",
    ) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let rows = stmt.query_map([user.id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    });
    if let Ok(iter) = rows {
        for (rid, name) in iter.filter_map(|r| r.ok()) {
            if let Some(wanted) = rids {
                if !wanted.contains(&rid) {
                    continue;
                }
            }
            out.entry(rid).or_insert(name);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 健康检查 / 网页远控
// ---------------------------------------------------------------------------

fn is_internal_ip(ip: &str) -> bool {
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

pub async fn health(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || health_sync(&state, &ctx)).await
}

fn health_sync(state: &AppState, ctx: &Ctx) -> Response {
    let db_ok = match state.pool.get() {
        Ok(conn) => conn
            .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
            .is_ok(),
        Err(_) => false,
    };
    // 健康检查是高频探针：只在键缺失/过期时才写一次（TTL 5s），不再每请求写缓存。
    let cache_ok = if state.cache_get_text("health:ping").as_deref() == Some("1") {
        true
    } else {
        state.cache_set_text("health:ping", "1", 5);
        state.cache_get_text("health:ping").as_deref() == Some("1")
    };
    let status = if !db_ok {
        "error"
    } else if !cache_ok {
        "degraded"
    } else {
        "ok"
    };
    let token = state.cfg.health_token.clone();
    let header_token = ctx.header("x-health-token");
    let privileged = is_internal_ip(&ctx.ip)
        || (!token.is_empty()
            && !header_token.is_empty()
            && constant_time_eq(header_token.as_bytes(), token.as_bytes()));
    let code = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if !privileged {
        return util::json_response(code, json!({ "status": status }));
    }
    util::json_response(
        code,
        json!({
            "status": status,
            "version": APP_VERSION,
            "database": if db_ok { "ok" } else { "error" },
            "cache": if cache_ok { "ok" } else { "error" },
            "cache_backend": state.cache_backend(),
            "debug": state.cfg.debug,
        }),
    )
}

fn web_token_rid(session_key: &str) -> String {
    format!("w{}", &sha256_hex(session_key.as_bytes())[..15])
}

/// webclient.ensure_web_token
fn ensure_web_token(
    state: &AppState,
    conn: &Connection,
    session: &Session,
    user: &User,
) -> Option<(String, String)> {
    let rid = web_token_rid(&session.key);
    let value = auth::web_token_value(state, &session.key);
    let expires_at = util::parse_dt(&session.expire_date);
    match auth::issue_token(
        conn,
        user,
        &rid,
        WEB_TOKEN_UUID,
        state.cfg.token_ttl_seconds,
        expires_at,
        Some(&value),
    ) {
        Ok(_) => Some((value, rid)),
        Err(_) => None,
    }
}

pub async fn webclient_auth(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || webclient_auth_sync(&state, &ctx)).await
}

fn webclient_auth_sync(state: &AppState, ctx: &Ctx) -> Response {
    if !(ctx.method == Method::GET || ctx.method == Method::HEAD) {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    match auth::current_console_user(state, &ctx.headers) {
        None => with_header(
            util::empty_response(StatusCode::UNAUTHORIZED),
            "cache-control",
            "no-store",
        ),
        Some((session, _user)) => {
            let rid = web_token_rid(&session.key);
            let resp = with_header(
                util::empty_response(StatusCode::NO_CONTENT),
                "x-webclient-session",
                &rid,
            );
            with_header(resp, "cache-control", "no-store")
        }
    }
}

fn split_host(host: &str) -> (String, bool) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((inside, tail)) = rest.split_once(']') {
            let has_port = tail.trim().starts_with(':');
            return (inside.to_string(), has_port);
        }
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            (name.to_string(), true)
        }
        _ => (host.to_string(), false),
    }
}

fn default_webclient_id_server(state: &AppState, ctx: &Ctx) -> String {
    let host = ctx.host.clone();
    let (hostname, has_port) = split_host(&host);
    let is_ip = hostname.parse::<IpAddr>().is_ok();
    if state.cfg.internal_proxy || state.cfg.behind_proxy {
        if is_ip || has_port {
            let scheme = if ctx.is_https() { "wss" } else { "ws" };
            return format!("{}://{}", scheme, host);
        }
        return host;
    }
    if has_port && !hostname.is_empty() {
        return if hostname.contains(':') {
            format!("[{}]", hostname)
        } else {
            hostname
        };
    }
    host
}

pub async fn webclient_config(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || webclient_config_sync(&state, &ctx)).await
}

fn webclient_config_sync(state: &AppState, ctx: &Ctx) -> Response {
    if !(ctx.method == Method::GET || ctx.method == Method::HEAD) {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let current = auth::current_console_user(state, &ctx.headers);
    let Some((session, user)) = current else {
        let resp = js_response(StatusCode::UNAUTHORIZED, "/* unauthorized */\n");
        let resp = with_header(resp, "cache-control", "no-store");
        let resp = with_header(resp, "x-content-type-options", "nosniff");
        return with_header(resp, "cross-origin-resource-policy", "same-origin");
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let id_server = if state.cfg.id_server.is_empty() {
        default_webclient_id_server(state, ctx)
    } else {
        state.cfg.id_server.clone()
    };
    let api_server = if state.cfg.api_server.is_empty() {
        ctx.absolute_root().trim_end_matches('/').to_string()
    } else {
        state.cfg.api_server.clone()
    };
    let Some((web_token, token_rid)) = ensure_web_token(state, &conn, &session, &user) else {
        return server_error();
    };
    let payload = json!({
        "force": true,
        "idServer": id_server,
        "apiServer": api_server,
        "relayServer": state.cfg.relay_server,
        "key": state.cfg.rustdesk_key,
        "accessToken": web_token,
        "userInfo": user.client_json(),
        "authCheckUrl": "/api/webclient/auth",
        "loginUrl": "/console/?next=/web/",
        "sessionId": token_rid,
    });
    let mut serialized = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    serialized = serialized
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let body = format!("window.RD_CONFIG = {};\n", serialized);
    let resp = js_response(StatusCode::OK, &body);
    let resp = with_header(resp, "cache-control", "no-store");
    let resp = with_header(resp, "x-content-type-options", "nosniff");
    with_header(resp, "cross-origin-resource-policy", "same-origin")
}

// ---------------------------------------------------------------------------
// 登录 / 登出 / 当前用户
// ---------------------------------------------------------------------------

pub async fn login_options(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || login_options_sync(&state, &ctx)).await
}

fn login_options_sync(state: &AppState, _ctx: &Ctx) -> Response {
    if !state.cfg.oidc_client_flow {
        return util::json_ok(json!([]));
    }
    let Ok(conn) = state.pool.get() else {
        return util::json_ok(json!([]));
    };
    let rows = crate::api_oidc::client_options(&conn, state);
    if rows.is_empty() {
        return util::json_ok(json!([]));
    }
    let items: Vec<Value> = rows
        .iter()
        .map(|(_, label)| json!({ "name": label }))
        .collect();
    let common = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
    let mut out: Vec<String> = vec![format!("common-oidc/{}", common)];
    for (op, _) in &rows {
        out.push(format!("oidc/{}", op));
    }
    util::json_ok(json!(out))
}

pub async fn login(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || login_sync(&state, &ctx)).await
}

fn login_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return util::json_ok(json!({ "error": "请求方式错误！请使用POST方式。" }));
    }
    let Some(data) = parse_json_body(ctx) else {
        return bad("请求体不是合法的 JSON");
    };
    if !data.is_object() {
        return bad("请求体格式错误");
    }
    let mut strs: Vec<String> = Vec::new();
    for key in ["username", "password", "id", "uuid", "type"] {
        match data.get(key) {
            None => strs.push(String::new()),
            Some(Value::String(s)) => strs.push(s.clone()),
            Some(_) => return bad("登录字段格式错误"),
        }
    }
    let username = strs[0].clone();
    let password = strs[1].clone();
    let rid = strs[2].clone();
    let uuid = strs[3].clone();
    let login_type = strs[4].clone();
    let auto_login = match data.get("autoLogin") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return bad("登录字段过长"),
    };
    let device_info = data.get("deviceInfo").cloned().unwrap_or_else(|| json!(""));
    if rid.chars().count() > 16 || uuid.chars().count() > 60 || login_type.chars().count() > 20 {
        return bad("登录字段过长");
    }
    if throttle::blocked(state, "api", &ctx.ip, &username)
        || throttle::ip_blocked(state, "api", &ctx.ip)
    {
        return bad_status(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试。");
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let user = models::get_user_by_username(&conn, &username);
    let verified = match &user {
        Some(u) => u.is_active && crate::crypto::verify_password(&password, &u.password),
        None => false,
    };
    if !verified {
        throttle::fail(state, "api", &ctx.ip, &username);
        throttle::ip_fail(state, "api", &ctx.ip);
        return util::json_ok(json!({ "error": "帐号或密码错误！请重试，多次重试后将被锁定IP！" }));
    }
    let Some(mut user) = user else {
        return util::json_ok(json!({ "error": "帐号或密码错误！请重试，多次重试后将被锁定IP！" }));
    };
    throttle::reset(state, "api", &ctx.ip, &username);
    if !user.is_active {
        return util::json_ok(json!({ "error": "该帐号已被禁用！" }));
    }
    let device_info_text =
        serde_json::to_string(&device_info).unwrap_or_else(|_| "\"\"".to_string());
    let _ = conn.execute(
        "UPDATE api_userprofile SET rid = ?1, uuid = ?2, autoLogin = ?3, rtype = ?4, deviceInfo = ?5 WHERE id = ?6",
        params![rid, uuid, if auto_login { 1 } else { 0 }, login_type, device_info_text, user.id],
    );
    user.rid = rid.clone();
    user.uuid = uuid.clone();
    user.auto_login = auto_login;
    user.rtype = login_type;
    user.device_info = device_info_text;
    if state.cfg.auto_bind_on_login {
        bind_device(&conn, &user, &rid, false, &uuid);
    }
    match auth::issue_token(
        &conn,
        &user,
        &rid,
        &uuid,
        state.cfg.token_ttl_seconds,
        None,
        None,
    ) {
        Ok((plain, _)) => util::json_ok(json!({
            "access_token": plain,
            "type": "access_token",
            "user": user.client_json(),
        })),
        Err(_) => server_error(),
    }
}

fn is_current_session_web_token(
    state: &AppState,
    headers: &HeaderMap,
    token: &ClientToken,
) -> bool {
    let Some((session, user)) = auth::current_console_user(state, headers) else {
        return false;
    };
    token.uuid == WEB_TOKEN_UUID
        && token.uid == user.id.to_string()
        && token.rid == web_token_rid(&session.key)
}

pub async fn logout(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || logout_sync(&state, &ctx)).await
}

fn logout_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return util::json_ok(json!({ "error": "请求方式错误！" }));
    }
    let Some((token, _user)) = authenticate_client(state, &ctx.headers, false) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let _ = conn.execute(
        "DELETE FROM api_rustdesktoken WHERE id = ?1",
        params![token.id],
    );
    let mut resp = util::json_ok(json!({ "code": 1 }));
    if is_current_session_web_token(state, &ctx.headers, &token) {
        if let Some(session) = auth::session_from_headers(state, &ctx.headers) {
            auth::delete_session(&conn, &session.key);
        }
        let cookie = "rdweb=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/";
        if let Ok(v) = HeaderValue::from_str(cookie) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

pub async fn current_user(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || current_user_sync(&state, &ctx)).await
}

fn current_user_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method == Method::GET {
        return util::json_ok(json!({ "error": "错误的提交方式！" }));
    }
    let Some((token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let mut data = user.client_json();
    data["access_token"] = json!(token.plain);
    data["type"] = json!("access_token");
    util::json_ok(data)
}

// ---------------------------------------------------------------------------
// 旧版地址簿 /api/ab、/api/ab/get
// ---------------------------------------------------------------------------

fn legacy_to_ab(conn: &Connection, user: &User) -> Option<Ab> {
    let ab = services::ensure_personal_ab(conn, user)?;
    let uid = user.id.to_string();
    // 绝大多数请求根本没有旧版数据可搬：先只读判断，避免每次 /api/ab GET 都开一个写事务。
    let has_legacy = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM api_rustdesktag WHERE uid = ?1) OR EXISTS(SELECT 1 FROM api_rustdeskpeer WHERE uid = ?1)",
            params![uid],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n != 0)
        .unwrap_or(false);
    if !has_legacy {
        return Some(ab);
    }
    // 旧版地址簿整份搬到新版：标签与联系人放在同一个事务里，避免中途失败留下半套数据。
    let Ok(tx) = conn.unchecked_transaction() else {
        return Some(ab);
    };
    if let Ok(mut stmt) =
        conn.prepare("SELECT tag_name, tag_color FROM api_rustdesktag WHERE uid = ?1 ORDER BY id")
    {
        let rows = stmt.query_map(params![uid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        });
        if let Ok(iter) = rows {
            for (name, color_text) in iter.filter_map(|r| r.ok()) {
                let color = normalize_color(Some(&Value::String(color_text)), &name);
                let _ = tx.execute(
                    "INSERT OR IGNORE INTO api_addressbooktag (ab_id, name, color, created_at) VALUES (?1, ?2, ?3, ?4)",
                    params![ab.id, name, color, fmt_dt(&now())],
                );
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT rid, rhash, username, hostname, platform, alias, tags FROM api_rustdeskpeer WHERE uid = ?1 ORDER BY id",
    ) {
        let rows = stmt.query_map(params![uid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            ))
        });
        if let Ok(iter) = rows {
            for (rid, rhash, username, hostname, platform, alias, tags) in iter.filter_map(|r| r.ok()) {
                let tags_value = Value::String(tags);
                let prepared = services::prepare_peer_tags(&tx, ab.id, Some(&tags_value));
                let t = fmt_dt(&now());
                let _ = tx.execute(
                    "INSERT OR IGNORE INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, ?7, '', ?8, '', ?9, ?9)",
                    params![ab.id, rid, rhash, username, hostname, platform, alias, prepared, t],
                );
            }
        }
    }
    let _ = tx.commit();
    Some(ab)
}

pub async fn ab_legacy(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_legacy_sync(&state, &ctx)).await
}

fn ab_legacy_sync(state: &AppState, ctx: &Ctx) -> Response {
    ab_legacy_impl(state, ctx, false)
}

pub async fn ab_get(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_get_sync(&state, &ctx)).await
}

fn ab_get_sync(state: &AppState, ctx: &Ctx) -> Response {
    ab_legacy_impl(state, ctx, true)
}

fn ab_legacy_impl(state: &AppState, ctx: &Ctx, force_get: bool) -> Response {
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Some(ab) = legacy_to_ab(&conn, &user) else {
        return server_error();
    };
    let method = if force_get {
        Method::GET
    } else {
        ctx.method.clone()
    };
    if method == Method::GET {
        let mut tag_names: Vec<Value> = Vec::new();
        let mut tag_colors = serde_json::Map::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT name, color FROM api_addressbooktag WHERE ab_id = ?1 ORDER BY id")
        {
            let rows = stmt.query_map(params![ab.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            });
            if let Ok(iter) = rows {
                for (name, color) in iter.filter_map(|r| r.ok()) {
                    let normalized = normalize_color(Some(&Value::from(color)), &name);
                    tag_colors.insert(name.clone(), json!(normalized));
                    tag_names.push(json!(name));
                }
            }
        }
        let dev_info = device_info_map(&conn, &user, None);
        let mut peers_result: Vec<Value> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT rid, username, hostname, alias, platform, tags, rhash FROM api_addressbookpeer WHERE ab_id = ?1 ORDER BY id",
        ) {
            let rows = stmt.query_map(params![ab.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                ))
            });
            if let Ok(iter) = rows {
                for (rid, username, hostname, alias, platform, tags, rhash) in iter.filter_map(|r| r.ok()) {
                    let info = dev_info.get(&rid);
                    let username = if username.is_empty() { info.map(|i| i.username.clone()).unwrap_or_default() } else { username };
                    let hostname = if hostname.is_empty() { info.map(|i| i.hostname.clone()).unwrap_or_default() } else { hostname };
                    let platform = if platform.is_empty() { info.map(|i| i.platform.clone()).unwrap_or_default() } else { platform };
                    let tag_list: Vec<Value> = tags
                        .split(',')
                        .filter(|t| !t.is_empty())
                        .map(|t| json!(t))
                        .collect();
                    peers_result.push(json!({
                        "id": rid,
                        "username": username,
                        "hostname": hostname,
                        "alias": alias,
                        "platform": platform,
                        "tags": tag_list,
                        "hash": rhash,
                    }));
                }
            }
        }
        let colors_text =
            serde_json::to_string(&Value::Object(tag_colors)).unwrap_or_else(|_| "{}".to_string());
        let data = json!({ "tags": tag_names, "peers": peers_result, "tag_colors": colors_text });
        let data_text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
        let updated_at = util::fmt_dt_iso(&now());
        return util::json_ok(json!({ "updated_at": updated_at, "data": data_text }));
    }
    let Some(postdata) = parse_json_body(ctx) else {
        return bad("请求体不是合法的 JSON");
    };
    if !postdata.is_object() {
        return bad("请求体格式错误");
    }
    let raw_data = postdata
        .get("data")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let data: Value = if is_py_falsy(&raw_data) {
        json!({})
    } else {
        match &raw_data {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(v) => v,
                Err(_) => return bad("data 字段不是合法的 JSON"),
            },
            _ => return bad("data 字段不是合法的 JSON"),
        }
    };
    if !data.is_object() {
        return bad("data 字段格式错误");
    }
    // 整份覆盖（先删后插）必须原子：否则并发客户端或中途失败会读到空地址簿。
    let Ok(tx) = conn.unchecked_transaction() else {
        return server_error();
    };
    if data.get("tags").is_some() {
        let tags_val = data.get("tags").cloned().unwrap_or(Value::Null);
        let tagnames: Vec<Value> = match tags_val {
            Value::Array(a) => a,
            _ => Vec::new(),
        };
        let colors_val = data
            .get("tag_colors")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let colors: Value = match &colors_val {
            Value::String(s) if !s.trim().is_empty() => match serde_json::from_str::<Value>(s) {
                Ok(v) => v,
                Err(_) => return bad("tag_colors 不是合法的 JSON"),
            },
            _ => json!({}),
        };
        let _ = tx.execute(
            "DELETE FROM api_addressbooktag WHERE ab_id = ?1",
            params![ab.id],
        );
        let mut seen: HashSet<String> = HashSet::new();
        for name_val in tagnames {
            let name = truncate_chars(pystr(Some(&name_val)).trim(), 64);
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let color_input = colors.get(&name).cloned().unwrap_or(Value::from(0));
            let color = normalize_color(Some(&color_input), &name);
            let _ = tx.execute(
                "INSERT INTO api_addressbooktag (ab_id, name, color, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![ab.id, name, color, fmt_dt(&now())],
            );
        }
    }
    if data.get("peers").is_some() {
        let peers_val = data.get("peers").cloned().unwrap_or(Value::Null);
        let peers: Vec<Value> = match peers_val {
            Value::Array(a) => a,
            _ => Vec::new(),
        };
        let _ = tx.execute(
            "DELETE FROM api_addressbookpeer WHERE ab_id = ?1",
            params![ab.id],
        );
        let mut seen: HashSet<String> = HashSet::new();
        let t = fmt_dt(&now());
        for one in peers {
            if !one.is_object() {
                continue;
            }
            let rid = pystr(one.get("id")).trim().to_string();
            if rid.is_empty() || !seen.insert(rid.clone()) {
                continue;
            }
            let tags_joined = match one.get("tags") {
                Some(Value::Array(a)) if !a.is_empty() => a
                    .iter()
                    .map(|t| pystr(Some(t)))
                    .collect::<Vec<_>>()
                    .join(","),
                _ => String::new(),
            };
            let _ = tx.execute(
                "INSERT INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, ?7, '', ?8, ?9, ?10, ?10)",
                params![
                    ab.id,
                    rid,
                    pystr(one.get("hash")),
                    pystr(one.get("username")),
                    pystr(one.get("hostname")),
                    pystr(one.get("platform")),
                    pystr(one.get("alias")),
                    tags_joined,
                    pystr(one.get("note")),
                    t
                ],
            );
        }
    }
    if tx.commit().is_err() {
        return server_error();
    }
    util::json_ok(json!({ "code": 1, "data": "ok" }))
}

fn is_py_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

// ---------------------------------------------------------------------------
// sysinfo / sysinfo_ver / heartbeat
// ---------------------------------------------------------------------------

fn apply_presets(
    state: &AppState,
    conn: &Connection,
    rid: &str,
    postdata: &Value,
) -> Result<(), String> {
    if !state.cfg.sysinfo_allow_presets {
        return Ok(());
    }
    let preset_name = get_s(postdata, "preset-device-name");
    let preset_user = get_s(postdata, "preset-device-username");
    if !preset_name.is_empty() || !preset_user.is_empty() {
        if let Some(dev) = models::latest_device(conn, rid) {
            if !preset_name.is_empty() {
                let _ = conn.execute(
                    "UPDATE api_rustdesdevice SET hostname = ?1 WHERE id = ?2",
                    params![truncate_chars(&preset_name, 100), dev.id],
                );
            }
            if !preset_user.is_empty() {
                let _ = conn.execute(
                    "UPDATE api_rustdesdevice SET username = ?1 WHERE id = ?2",
                    params![truncate_chars(&preset_user, 100), dev.id],
                );
            }
        }
    }
    let owner_uid: Option<String> = conn
        .query_row(
            "SELECT uid FROM api_rustdeskpeer WHERE rid = ?1 ORDER BY id LIMIT 1",
            params![rid],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(owner_uid) = owner_uid else {
        return Ok(());
    };
    let Ok(uid_num) = owner_uid.parse::<i64>() else {
        return Ok(());
    };
    let Some(user) = models::get_user(conn, uid_num) else {
        return Ok(());
    };
    let owned: bool = conn
        .query_row(
            "SELECT 1 FROM api_rustdeskpeer WHERE uid = ?1 AND rid = ?2 LIMIT 1",
            params![user.id.to_string(), rid],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !owned {
        return Ok(());
    }
    let ab_name = truncate_chars(get_s(postdata, "preset-address-book-name").trim(), 64);
    if !ab_name.is_empty() {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM api_addressbook WHERE owner_id = ?1 AND name = ?2 AND is_personal = 0 ORDER BY id LIMIT 1",
                params![user.id, ab_name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let ab_id = match existing {
            Some(id) => id,
            None => {
                let guid = services::new_guid();
                let t = fmt_dt(&now());
                let _ = conn.execute(
                    "INSERT INTO api_addressbook (guid, name, note, info, rule, is_personal, created_at, updated_at, owner_id) \
                     VALUES (?1, ?2, '', '', 2, 0, ?3, ?3, ?4)",
                    params![guid, ab_name, t, user.id],
                );
                conn.last_insert_rowid()
            }
        };
        let peer_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM api_addressbookpeer WHERE ab_id = ?1 AND rid = ?2 LIMIT 1",
                params![ab_id, rid],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let peer_id = match peer_id {
            Some(id) => id,
            None => {
                let t = fmt_dt(&now());
                let _ = conn.execute(
                    "INSERT INTO api_addressbookpeer (ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at) \
                     VALUES (?1, ?2, '', '', '', '', '', '', '', '', '', ?3, ?3)",
                    params![ab_id, rid, t],
                );
                conn.last_insert_rowid()
            }
        };
        let tag = truncate_chars(get_s(postdata, "preset-address-book-tag").trim(), 60);
        if !tag.is_empty() {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO api_addressbooktag (ab_id, name, color, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![ab_id, tag, normalize_color(Some(&Value::from(0)), &tag), fmt_dt(&now())],
            );
            let current_tags: String = conn
                .query_row(
                    "SELECT tags FROM api_addressbookpeer WHERE id = ?1",
                    params![peer_id],
                    |r| r.get::<_, Option<String>>(0).map(|v| v.unwrap_or_default()),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default();
            let mut existing_tags: Vec<String> = current_tags
                .split(',')
                .filter(|t| !t.is_empty())
                .take(15)
                .map(|t| t.to_string())
                .collect();
            if !existing_tags.iter().any(|t| t == &tag) {
                existing_tags.push(tag.clone());
                let _ = conn.execute(
                    "UPDATE api_addressbookpeer SET tags = ?1 WHERE id = ?2",
                    params![existing_tags.join(","), peer_id],
                );
            }
        }
        let alias = truncate_chars(get_s(postdata, "preset-address-book-alias").trim(), 128);
        if !alias.is_empty() {
            let _ = conn.execute(
                "UPDATE api_addressbookpeer SET alias = ?1 WHERE id = ?2",
                params![alias, peer_id],
            );
        }
        let password = get_s(postdata, "preset-address-book-password")
            .trim()
            .to_string();
        if !password.is_empty() {
            // 这里找到的地址簿恒为非个人簿（查询条件 is_personal=0），密码走加密存储。
            match state.secrets.encrypt(&truncate_chars(&password, 128)) {
                Ok(enc) => {
                    let _ = conn.execute(
                        "UPDATE api_addressbookpeer SET password = ?1 WHERE id = ?2",
                        params![enc, peer_id],
                    );
                }
                Err(e) => {
                    return Err(format!(
                        "preset address book password encrypt failed: {}",
                        e
                    ));
                }
            }
        }
        let mut note = get_s(postdata, "preset-address-book-note")
            .trim()
            .to_string();
        if note.is_empty() {
            note = get_s(postdata, "preset-note").trim().to_string();
        }
        if !note.is_empty() {
            let _ = conn.execute(
                "UPDATE api_addressbookpeer SET note = ?1 WHERE id = ?2",
                params![truncate_chars(&note, 200), peer_id],
            );
        }
        let _ = conn.execute(
            "UPDATE api_addressbookpeer SET updated_at = ?1 WHERE id = ?2",
            params![fmt_dt(&now()), peer_id],
        );
    }
    let group_name = truncate_chars(get_s(postdata, "preset-device-group-name").trim(), 64);
    if !group_name.is_empty() {
        let gid: Option<i64> = conn
            .query_row(
                "SELECT id FROM api_devicegroup WHERE owner_id = ?1 AND name = ?2 ORDER BY id LIMIT 1",
                params![user.id, group_name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let gid = match gid {
            Some(g) => g,
            None => {
                let guid = services::new_guid();
                let t = fmt_dt(&now());
                let _ = conn.execute(
                    "INSERT INTO api_devicegroup (guid, owner_id, name, note, created_at, updated_at) VALUES (?1, ?2, ?3, '', ?4, ?4)",
                    params![guid, user.id, group_name, t],
                );
                conn.last_insert_rowid()
            }
        };
        let _ = conn.execute(
            "INSERT OR IGNORE INTO api_devicegrouppeer (group_id, rid, created_at) VALUES (?1, ?2, ?3)",
            params![gid, rid, fmt_dt(&now())],
        );
    }
    Ok(())
}

pub async fn sysinfo(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || sysinfo_sync(&state, &ctx)).await
}

fn sysinfo_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    if rate_limited(
        state,
        "sysinfo",
        &ctx.ip,
        state.cfg.systeminfo_rate_limit,
        60,
    ) {
        // Python 这处没写 content_type，原 Python 版 默认 text/html; charset=utf-8。
        return axum::response::IntoResponse::into_response((
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "TOO_MANY_REQUESTS",
        ));
    }
    let Some(postdata) = parse_json_body(ctx) else {
        return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
    };
    if !postdata.is_object() {
        return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
    }
    let rid = get_or_empty(&postdata, "id").trim().to_string();
    let uuid = get_or_empty(&postdata, "uuid").trim().to_string();
    if rid.is_empty() || uuid.is_empty() || rid.chars().count() > 60 || uuid.chars().count() > 100 {
        return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let device = models::latest_device(&conn, &rid);
    let auth_pair = authenticate_client(state, &ctx.headers, true);
    let token = auth_pair.as_ref().map(|(t, _)| t.clone());
    let auth_user = auth_pair.as_ref().map(|(_, u)| u.clone());
    let token_matches = match (&token, &auth_user) {
        (Some(t), Some(_)) => t.uuid != WEB_TOKEN_UUID && t.rid == rid && t.uuid == uuid,
        _ => false,
    };
    let has_identity = device.as_ref().map(|d| !d.uuid.is_empty()).unwrap_or(false);
    let uuid_changed = has_identity && device.as_ref().map(|d| d.uuid != uuid).unwrap_or(false);
    let now_dt = now();
    let reregister_open = uuid_changed
        && device
            .as_ref()
            .and_then(|d| d.reregister_until.as_ref())
            .and_then(|s| util::parse_dt(s))
            .map(|d| d >= now_dt)
            .unwrap_or(false);
    if uuid_changed {
        let authorized = auth_user
            .as_ref()
            .map(|u| can_manage_device(&conn, u, &rid))
            .unwrap_or(false);
        if !authorized {
            if reregister_open {
                if let Some(d) = &device {
                    let _ = conn.execute(
                        "UPDATE api_rustdesdevice SET pending_uuid = ?1, pending_at = ?2 WHERE id = ?3 AND uuid = ?4 AND reregister_until = ?5",
                        params![uuid, fmt_dt(&now_dt), d.id, d.uuid, d.reregister_until.clone().unwrap_or_default()],
                    );
                }
            }
            return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
        }
    } else if device.is_none() {
        // 新客户端允许匿名上报，但只创建未归属设备。
    } else if !has_identity {
        let allowed = token_matches
            || auth_user
                .as_ref()
                .map(|u| can_manage_device(&conn, u, &rid))
                .unwrap_or(false);
        if !allowed {
            return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
        }
    }
    let cpu = truncate_chars(&get_s(&postdata, "cpu"), 100);
    let hostname = truncate_chars(&get_s(&postdata, "hostname"), 100);
    let memory = truncate_chars(&get_s(&postdata, "memory"), 100);
    let os_name = truncate_chars(&get_s(&postdata, "os"), 100);
    let username = truncate_chars(
        &match postdata.get("username") {
            None => "-".to_string(),
            Some(v) => crate::req::pystr(Some(v)),
        },
        100,
    );
    let version = truncate_chars(&get_s(&postdata, "version"), 100);
    if device.is_none() {
        let t = fmt_dt(&now_dt);
        let _ = conn.execute(
            "INSERT INTO api_rustdesdevice (rid, cpu, hostname, memory, os, uuid, username, version, create_time, update_time, pending_uuid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, '')",
            params![rid, cpu, hostname, memory, os_name, uuid, username, version, t],
        );
    } else if let Some(d) = &device {
        let mut sql = String::from(
            "UPDATE api_rustdesdevice SET rid = ?1, uuid = ?2, cpu = ?3, hostname = ?4, memory = ?5, os = ?6, username = ?7, version = ?8",
        );
        if uuid_changed {
            sql.push_str(", pending_uuid = '', pending_at = NULL, reregister_until = NULL");
        }
        sql.push_str(" WHERE id = ?9 AND uuid = ?10");
        let changed = conn
            .execute(
                &sql,
                params![rid, uuid, cpu, hostname, memory, os_name, username, version, d.id, d.uuid],
            )
            .unwrap_or(0);
        if changed == 0 {
            return util::text_response(StatusCode::OK, "ID_NOT_FOUND");
        }
    }
    if let Err(e) = apply_presets(state, &conn, &rid, &postdata) {
        eprintln!("{}", e);
        return server_error();
    }
    util::text_response(StatusCode::OK, "SYSINFO_UPDATED")
}

pub async fn sysinfo_ver(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || sysinfo_ver_sync(&state, &ctx)).await
}

fn sysinfo_ver_sync(_state: &AppState, _ctx: &Ctx) -> Response {
    util::text_response(StatusCode::OK, "1")
}

pub async fn heartbeat(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || heartbeat_sync(&state, &ctx)).await
}

fn heartbeat_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    if rate_limited(
        state,
        "heartbeat",
        &ctx.ip,
        state.cfg.heartbeat_rate_limit,
        60,
    ) {
        return bad_status(StatusCode::TOO_MANY_REQUESTS, "请求过于频繁，请稍后再试");
    }
    let Some(postdata) = parse_json_body(ctx) else {
        return bad("请求体不是合法的 JSON");
    };
    if !postdata.is_object() {
        return bad("请求体格式错误");
    }
    let rid = get_or_empty(&postdata, "id");
    let uuid = get_or_empty(&postdata, "uuid");
    if !rid.is_empty() && !uuid.is_empty() {
        let Ok(conn) = state.pool.get() else {
            return server_error();
        };
        let t = now();
        let stale = t - Duration::seconds(state.cfg.heartbeat_device_touch_seconds);
        let device = models::latest_device(&conn, &rid);
        if let Some(d) = &device {
            let update_time = d.update_time.as_ref().and_then(|s| util::parse_dt(s));
            if d.uuid == uuid && update_time.map(|ut| ut <= stale).unwrap_or(false) {
                let _ = conn.execute(
                    "UPDATE api_rustdesdevice SET update_time = ?1 WHERE id = ?2 AND uuid = ?3 AND update_time <= ?4",
                    params![fmt_dt(&t), d.id, uuid, fmt_dt(&stale)],
                );
            }
        }
        if device.is_none() || device.as_ref().map(|d| d.uuid != uuid).unwrap_or(false) {
            return util::json_ok(json!({ "sysinfo": true }));
        }
        let renew_before = t + Duration::seconds(state.cfg.heartbeat_token_refresh_seconds);
        let owner_uid: Option<String> = conn
            .query_row(
                "SELECT uid FROM api_rustdeskpeer WHERE rid = ?1 ORDER BY id LIMIT 1",
                params![rid],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(uid) = owner_uid {
            // 心跳续期同样受绝对有效期约束：拿到候选行的签发时间后再算新过期时间。
            let candidate: Option<(Option<String>, String)> = conn
                .query_row(
                    "SELECT create_time, expires_at FROM api_rustdesktoken WHERE uid = ?1 AND rid = ?2 AND uuid = ?3 AND expires_at > ?4 AND expires_at < ?5 ORDER BY id LIMIT 1",
                    params![uid, rid, uuid, fmt_dt(&t), fmt_dt(&renew_before)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((created_text, exp_text)) = candidate {
                let created = created_text.as_deref().and_then(util::parse_dt);
                if let Some(new_exp) = auth::renewal_expiry(
                    t,
                    created,
                    state.cfg.token_ttl_seconds,
                    state.cfg.token_absolute_ttl_seconds,
                ) {
                    let _ = conn.execute(
                        "UPDATE api_rustdesktoken SET expires_at = ?1 WHERE uid = ?2 AND rid = ?3 AND uuid = ?4 AND expires_at = ?5",
                        params![fmt_dt(&new_exp), uid, rid, uuid, exp_text],
                    );
                }
            }
        }
    }
    let _ = authenticate_client(state, &ctx.headers, true);
    util::json_ok(json!({ "data": "在线" }))
}

// ---------------------------------------------------------------------------
// 审计 /api/audit[/conn|/file|/alarm]、PUT /api/audit
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ConnLogRow {
    pub id: i64,
}

fn visible_conn_logs(conn: &Connection, user: &User, token: &ClientToken) -> Vec<ConnLogRow> {
    let owned: HashSet<String> = models::owned_rids(conn, user.id).into_iter().collect();
    let can_manage_token_rid = can_manage_device(conn, user, &token.rid);
    let mut out: Vec<ConnLogRow> = Vec::new();
    let Ok(mut stmt) = conn.prepare("SELECT id, rid, from_id FROM api_connlog ORDER BY id") else {
        return out;
    };
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        ))
    });
    if let Ok(iter) = rows {
        for (id, rid, from_id) in iter.filter_map(|r| r.ok()) {
            let visible = if user.is_admin {
                true
            } else {
                owned.contains(&rid)
                    || owned.contains(&from_id)
                    || (can_manage_token_rid && (rid == token.rid || from_id == token.rid))
            };
            if visible {
                out.push(ConnLogRow { id });
            }
        }
    }
    out
}

fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn convert_filesize(size: i64) -> String {
    if size == 0 {
        return "0B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
    let i = (((size as f64).ln()) / 1024f64.ln()).floor().max(0.0) as usize;
    let i = i.min(units.len() - 1);
    let p = 1024f64.powi(i as i32);
    let s = util::round_half_even(size as f64 / p, 2);
    format!("{} {}", util::py_round_str(s, 2), units[i])
}

pub async fn audit(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || audit_sync(&state, &ctx)).await
}

fn audit_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    if rate_limited(state, "audit", &ctx.ip, state.cfg.audit_rate_limit, 60) {
        return bad_status(StatusCode::TOO_MANY_REQUESTS, "请求过于频繁，请稍后再试");
    }
    let Some(postdata) = parse_json_body(ctx) else {
        return bad("数据格式错误");
    };
    if !postdata.is_object() {
        return bad("数据格式错误");
    }
    let rid = get_or_empty(&postdata, "id").trim().to_string();
    let uuid = get_or_empty(&postdata, "uuid").trim().to_string();
    if rid.is_empty() || uuid.is_empty() || rid.chars().count() > 20 || uuid.chars().count() > 60 {
        return bad("缺少有效的设备标识");
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let registered: Option<String> = conn
        .query_row(
            "SELECT uuid FROM api_rustdesdevice WHERE rid = ?1 ORDER BY update_time DESC, id DESC LIMIT 1",
            params![rid],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    if registered.as_deref() != Some(uuid.as_str()) {
        return util::empty_response(StatusCode::FORBIDDEN);
    }
    let conn_id_full = get_or_empty(&postdata, "conn_id");
    let conn_id = truncate_chars(&conn_id_full, 10);
    let audit_type = postdata
        .get("action")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let t = fmt_dt(&now());
    if audit_type == Value::String("new".to_string()) {
        let from_ip = truncate_chars(&get_or_empty(&postdata, "ip"), 30);
        let session_id = truncate_chars(&get_or_empty(&postdata, "session_id"), 60);
        let _ = conn.execute(
            "INSERT INTO api_connlog (action, conn_id, from_ip, from_id, rid, conn_start, session_id, uuid, note) \
             VALUES ('new', ?1, ?2, '', ?3, ?4, ?5, ?6, '')",
            params![
                if conn_id.is_empty() { None } else { Some(conn_id.clone()) },
                from_ip,
                rid,
                t,
                if session_id.is_empty() { None } else { Some(session_id) },
                uuid
            ],
        );
    } else if audit_type == Value::String("close".to_string()) {
        if !conn_id.is_empty() {
            let _ = conn.execute(
                "UPDATE api_connlog SET conn_end = ?1 WHERE rid = ?2 AND uuid = ?3 AND conn_id = ?4 AND action = 'new' AND conn_end IS NULL",
                params![t, rid, uuid, conn_id],
            );
        }
    } else if postdata.get("typ").is_some() {
        let typ_text = truncate_chars(&crate::req::pystr(postdata.get("typ")), 60);
        let info_text = truncate_chars(&crate::req::pystr(postdata.get("info")), 500);
        let _ = conn.execute(
            "INSERT INTO api_connlog (action, conn_id, from_ip, from_id, rid, conn_start, session_id, uuid, note) \
             VALUES ('alarm', ?1, '', '', ?2, ?3, ?4, ?5, ?6)",
            params![
                if conn_id.is_empty() { None } else { Some(conn_id.clone()) },
                rid,
                t,
                typ_text,
                uuid,
                info_text
            ],
        );
    } else if postdata.get("is_file").is_some() {
        let info_raw = postdata
            .get("info")
            .cloned()
            .unwrap_or(Value::String("{}".to_string()));
        let mut info_val: Value = if is_py_falsy(&info_raw) {
            Value::String("{}".to_string())
        } else {
            info_raw
        };
        if let Value::String(s) = &info_val {
            info_val = serde_json::from_str(s).unwrap_or_else(|_| json!({}));
        }
        if !info_val.is_object() {
            return bad("文件审计信息格式错误");
        }
        let files_val = info_val.get("files").cloned().unwrap_or(Value::Null);
        let files: Vec<Value> = if is_py_falsy(&files_val) {
            Vec::new()
        } else {
            match files_val {
                Value::Array(a) => a,
                _ => return bad("文件列表格式错误"),
            }
        };
        let mut names: Vec<String> = Vec::new();
        let mut total: i64 = 0;
        for item in files.iter().take(10) {
            let mut name = String::new();
            let mut size: i64 = 0;
            if let Value::Array(arr) = item {
                if !arr.is_empty() {
                    let first = &arr[0];
                    name = if is_py_falsy(first) {
                        String::new()
                    } else {
                        crate::req::pystr(Some(first))
                    };
                    if arr.len() > 1 {
                        let second = &arr[1];
                        let raw = if is_py_falsy(second) {
                            Some(0)
                        } else {
                            py_int(second)
                        };
                        size = match raw {
                            Some(v) => v.clamp(0, i64::MAX),
                            None => 0,
                        };
                    }
                }
            }
            total = total.saturating_add(size);
            if !name.is_empty() {
                names.push(name);
            }
        }
        let path = get_or_empty(&postdata, "path").trim().to_string();
        let is_file = match postdata.get("is_file") {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
            _ => false,
        };
        let display: String = if is_file && !path.is_empty() {
            path.clone()
        } else if !names.is_empty() {
            let base = path.trim_end_matches(['/', '\\']).to_string();
            if names.len() == 1 {
                format!(
                    "{}{}{}",
                    base,
                    if base.is_empty() { "" } else { "/" },
                    names[0]
                )
            } else {
                format!(
                    "{}{} 个文件",
                    if base.is_empty() {
                        String::new()
                    } else {
                        format!("{}/", base)
                    },
                    names.len()
                )
            }
        } else {
            path.clone()
        };
        let type_val = postdata.get("type").cloned().unwrap_or(Value::from(0));
        let direction = if is_py_falsy(&type_val) {
            0
        } else {
            match py_int(&type_val) {
                Some(v) => v,
                None => return bad("文件传输方向格式错误"),
            }
        };
        if direction < 0 || direction > i32::MAX as i64 {
            return bad("文件传输方向超出范围");
        }
        let peer_id = truncate_chars(&get_or_empty(&postdata, "peer_id"), 20);
        let info_ip = truncate_chars(&get_or_empty(&info_val, "ip"), 20);
        let _ = conn.execute(
            "INSERT INTO api_filelog (file, remote_id, user_id, user_ip, filesize, direction, logged_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                truncate_chars(&display, 500),
                rid,
                peer_id,
                info_ip,
                convert_filesize(total),
                direction,
                t
            ],
        );
    } else if !conn_id.is_empty() {
        let session_id = truncate_chars(&get_or_empty(&postdata, "session_id"), 60);
        let peer_from: Option<String> = match postdata.get("peer") {
            Some(Value::Array(a)) if !a.is_empty() => {
                let first = &a[0];
                Some(truncate_chars(
                    &if is_py_falsy(first) {
                        String::new()
                    } else {
                        crate::req::pystr(Some(first))
                    },
                    20,
                ))
            }
            _ => None,
        };
        match peer_from {
            Some(from_id) => {
                let _ = conn.execute(
                    "UPDATE api_connlog SET session_id = ?1, from_id = ?2 WHERE rid = ?3 AND uuid = ?4 AND conn_id = ?5 AND action = 'new' AND conn_end IS NULL",
                    params![session_id, from_id, rid, uuid, conn_id],
                );
            }
            None => {
                let _ = conn.execute(
                    "UPDATE api_connlog SET session_id = ?1 WHERE rid = ?2 AND uuid = ?3 AND conn_id = ?4 AND action = 'new' AND conn_end IS NULL",
                    params![session_id, rid, uuid, conn_id],
                );
            }
        }
    }
    util::empty_response(StatusCode::OK)
}

pub async fn audit_note(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || audit_note_sync(&state, &ctx)).await
}

fn audit_note_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::PUT {
        return bad_status(StatusCode::METHOD_NOT_ALLOWED, "请求方式错误！");
    }
    let Some((token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Some(postdata) = parse_json_body(ctx) else {
        return bad("请求体不是合法的 JSON");
    };
    if !postdata.is_object() {
        return bad("请求体格式错误");
    }
    let guid = get_or_empty(&postdata, "guid");
    let note_val = postdata
        .get("note")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    if !guid.is_ascii()
        || !guid.chars().all(|c| c.is_ascii_digit())
        || guid.is_empty()
        || guid.len() > 10
    {
        return bad("无效的审计记录");
    }
    let note = match &note_val {
        Value::String(s) if s.chars().count() <= 500 => s.clone(),
        _ => return bad("备注最多 500 字符"),
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let target: i64 = guid.parse().unwrap_or(-1);
    let visible = visible_conn_logs(&conn, &user, &token);
    let Some(row) = visible.into_iter().find(|r| r.id == target) else {
        return bad_status(StatusCode::NOT_FOUND, "审计记录不存在");
    };
    let changed = conn
        .execute(
            "UPDATE api_connlog SET note = ?1 WHERE id = ?2",
            params![note, row.id],
        )
        .unwrap_or(0);
    if changed == 0 {
        return bad_status(StatusCode::NOT_FOUND, "审计记录不存在");
    }
    util::json_ok(json!({ "code": 1, "data": "ok" }))
}

// ---------------------------------------------------------------------------
// 切换授权 / 录像上传（占位）
// ---------------------------------------------------------------------------

pub async fn switch_grant(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || switch_grant_sync(&state, &ctx)).await
}

fn switch_grant_sync(_state: &AppState, _ctx: &Ctx) -> Response {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    util::json_ok(json!({ "accepted": false, "server_time": secs }))
}

pub async fn record_upload(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || record_upload_sync(&state, &ctx)).await
}

fn record_upload_sync(_state: &AppState, _ctx: &Ctx) -> Response {
    bad_status(StatusCode::GONE, "服务端录像上传已停用")
}

// ---------------------------------------------------------------------------
// 首页跳转 / 旧版入口 /api/user_action
// ---------------------------------------------------------------------------

pub async fn index(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || index_sync(&state, &ctx)).await
}

fn index_sync(_state: &AppState, _ctx: &Ctx) -> Response {
    redirect("/console/")
}

fn clear_rdweb_cookie(resp: &mut Response) {
    let cookie = "rdweb=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/";
    if let Ok(v) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

pub async fn user_action(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || user_action_sync(&state, &ctx)).await
}

fn user_action_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::POST {
        return redirect("/console/");
    }
    match ctx.q("action").as_str() {
        "register" => user_register(state, ctx),
        "logout" => user_logout(state, ctx),
        "login" => util::json_response(
            StatusCode::GONE,
            json!({ "code": 0, "msg": "旧版登录页已下线，请使用 /console/ 登录。" }),
        ),
        _ => util::json_response(
            StatusCode::BAD_REQUEST,
            json!({ "code": 0, "msg": "unknown action" }),
        ),
    }
}

fn user_register(state: &AppState, ctx: &Ctx) -> Response {
    let fail = |msg: &str| util::json_ok(json!({ "code": 0, "msg": msg }));
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let form = crate::req::parse_query(&String::from_utf8_lossy(&ctx.body));
    let username = form.get("user").cloned().unwrap_or_default();
    let password = form.get("pwd").cloned().unwrap_or_default();
    if !console_api::allow_registration(&conn, state) {
        return fail("当前未开放注册，请联系管理员！");
    }
    if models::count_users(&conn) == 0 {
        return fail("系统尚未初始化，请先创建管理员。");
    }
    let ulen = username.chars().count();
    if !(3..=50).contains(&ulen) {
        return fail("用户名长度需在 3~50 位之间");
    }
    let plen = password.chars().count();
    if !(8..=20).contains(&plen) {
        return fail("密码长度不符合要求, 应在8~20位。");
    }
    // 原 Python 版 这里传的是 UserProfile(username=username)，相似度校验要能看到用户名。
    let candidate = console_api::dummy_user(&username);
    if let Some(msg) = console_api::password_problem(&password, Some(&candidate)) {
        return fail(&msg);
    }
    if rate_limited(
        state,
        "register",
        &ctx.ip,
        state.cfg.register_max_per_hour,
        3600,
    ) {
        return util::json_response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "code": 0, "msg": "该网络注册次数已达上限，请稍后再试或联系管理员" }),
        );
    }
    if models::get_user_by_username(&conn, &username).is_some() {
        return fail("用户名已存在。");
    }
    let hash = crate::crypto::hash_password(&password);
    let inserted = conn.execute(
        "INSERT INTO api_userprofile (password, last_login, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject) VALUES (?1, NULL, 0, ?2, '', '', 1, '', '', 1, 0, '', '', '', '', 1, '', '')",
        params![hash, username],
    );
    if inserted.is_err() {
        return fail("用户名已存在。");
    }
    util::json_ok(json!({ "code": 1, "msg": "" }))
}

fn user_logout(state: &AppState, ctx: &Ctx) -> Response {
    // views_front.py::user_logout 带 @csrf_protect：双提交校验不过就 403，不能白嫖登出。
    let session = auth::session_from_headers(state, &ctx.headers);
    if !auth::csrf_valid(&ctx.method, &ctx.headers, session.as_ref()) {
        return util::json_response(
            StatusCode::FORBIDDEN,
            json!({ "ok": false, "msg": "CSRF 校验失败" }),
        );
    }
    if let Ok(conn) = state.pool.get() {
        if let Some((session, user)) = auth::current_console_user(state, &ctx.headers) {
            let rid = web_token_rid(&session.key);
            let _ = conn.execute(
                "DELETE FROM api_rustdesktoken WHERE uid = ?1 AND rid = ?2",
                params![user.id.to_string(), rid],
            );
            auth::delete_session(&conn, &session.key);
        }
    }
    let mut resp = util::json_ok(json!({ "code": 1, "msg": "ok" }));
    clear_rdweb_cookie(&mut resp);
    // 原 Python 版 auth.logout() 会 flush 会话并删除 sessionid Cookie，这里同样下发过期 Cookie。
    if let Ok(v) = HeaderValue::from_str(
        "sessionid=\"\"; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/; SameSite=Lax",
    ) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}
