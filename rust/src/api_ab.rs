//! 新版地址簿与设备/用户列表（对应 api/views_pro.py 行 57–972 与 1203–1233）。

use crate::api_client::{
    bad, bad_status, can_manage_device, device_group_names, device_info_map, device_is_assigned,
    unauthorized, DevInfo,
};
use crate::auth::authenticate_client;
use crate::models::{self, platform_from_os};
use crate::req::{get_s, into_ctx, page_params, pystr, Ctx};
use crate::services::{self, Ab};
use crate::state::AppState;
use crate::tag_colors::normalize_color;
use crate::util::{self, fmt_dt, now, truncate_chars};
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// 通用小工具
// ---------------------------------------------------------------------------

fn empty_ok() -> Response {
    util::empty_response(StatusCode::OK)
}

fn server_error() -> Response {
    util::json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "服务暂不可用" }),
    )
}

fn ab_not_found() -> Response {
    bad_status(StatusCode::NOT_FOUND, "地址簿不存在")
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

/// Python 的 str(v or "")。
fn or_empty_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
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
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn color_i64(c: i64, name: &str) -> i64 {
    normalize_color(Some(&Value::from(c)), name)
}

fn split_tags(tags: &str) -> Vec<String> {
    tags.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn in_placeholders(n: usize) -> String {
    (0..n).map(|_| "?").collect::<Vec<_>>().join(",")
}

fn text_val(s: &str) -> SqlValue {
    SqlValue::Text(s.to_string())
}

fn int_val(i: i64) -> SqlValue {
    SqlValue::Integer(i)
}

fn sql_u16(err: (u16, String)) -> Response {
    // Python: status=400 if exc.status == 409 else exc.status
    let (status, msg) = err;
    let code = if status == 409 {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST)
    };
    bad_status(code, &msg)
}

// ---------------------------------------------------------------------------
// 地址簿联系人行
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct PeerRow {
    id: i64,
    ab_id: i64,
    rid: String,
    rhash: String,
    password: String,
    username: String,
    hostname: String,
    platform: String,
    alias: String,
    login_name: String,
    tags: String,
    note: String,
}

fn peer_from_row(r: &rusqlite::Row) -> rusqlite::Result<PeerRow> {
    Ok(PeerRow {
        id: r.get(0)?,
        ab_id: r.get(1)?,
        rid: r.get(2)?,
        rhash: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        password: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        username: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        hostname: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        platform: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        alias: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        login_name: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        tags: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        note: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
    })
}

const PEER_SELECT: &str = "SELECT id, ab_id, rid, rhash, password, username, hostname, platform, alias, login_name, tags, note FROM api_addressbookpeer";

fn peer_by_rid(conn: &Connection, ab_id: i64, rid: &str) -> Option<PeerRow> {
    let sql = format!(
        "{} WHERE ab_id = ?1 AND rid = ?2 ORDER BY id LIMIT 1",
        PEER_SELECT
    );
    conn.query_row(&sql, params![ab_id, rid], peer_from_row)
        .optional()
        .ok()
        .flatten()
}

fn save_peer(conn: &Connection, peer: &PeerRow) {
    let t = fmt_dt(&now());
    let _ = conn.execute(
        "UPDATE api_addressbookpeer SET rhash = ?1, password = ?2, username = ?3, hostname = ?4, platform = ?5, alias = ?6, login_name = ?7, tags = ?8, note = ?9, updated_at = ?10 WHERE id = ?11",
        params![
            peer.rhash,
            peer.password,
            peer.username,
            peer.hostname,
            peer.platform,
            peer.alias,
            peer.login_name,
            peer.tags,
            peer.note,
            t,
            peer.id
        ],
    );
}

/// views_pro._apply_peer_fields
fn apply_peer_fields(
    state: &AppState,
    conn: &Connection,
    peer: &mut PeerRow,
    data: &Value,
    personal: bool,
) -> Result<(), String> {
    if personal {
        if data.get("hash").is_some() {
            peer.rhash = or_empty_str(data.get("hash"));
        }
        peer.password.clear();
    } else {
        if data.get("password").is_some() {
            let raw = or_empty_str(data.get("password"));
            peer.password = state.secrets.encrypt(&raw)?;
        }
        peer.rhash.clear();
    }
    if data.get("username").is_some() {
        peer.username = or_empty_str(data.get("username"));
    }
    if data.get("hostname").is_some() {
        peer.hostname = or_empty_str(data.get("hostname"));
    }
    if data.get("platform").is_some() {
        peer.platform = or_empty_str(data.get("platform"));
    }
    if data.get("alias").is_some() {
        peer.alias = or_empty_str(data.get("alias"));
    }
    if data.get("note").is_some() {
        peer.note = or_empty_str(data.get("note"));
    }
    if data.get("loginName").is_some() {
        peer.login_name = or_empty_str(data.get("loginName"));
    }
    if let Some(v) = data.get("tags") {
        let names = services::normalize_tag_names(Some(v));
        services::ensure_tag_rows(conn, peer.ab_id, &names);
        peer.tags = names.join(",");
    }
    Ok(())
}

/// views_pro._peer_json
fn peer_json(
    state: &AppState,
    peer: &PeerRow,
    ab_personal: bool,
    group_names: &HashMap<String, String>,
    dev_info: &HashMap<String, DevInfo>,
) -> Value {
    let tags = split_tags(&peer.tags);
    let empty_info = DevInfo::default();
    let info = dev_info.get(&peer.rid).unwrap_or(&empty_info);
    let password = if ab_personal {
        String::new()
    } else {
        match state.secrets.decrypt(&peer.password) {
            Ok(v) => v,
            Err(e) => {
                // 单行密文损坏不能让整个列表 500；记录日志并返回空密码。
                eprintln!("address book peer decrypt failed: {}", e);
                String::new()
            }
        }
    };
    let username = if peer.username.is_empty() {
        info.username.clone()
    } else {
        peer.username.clone()
    };
    let hostname = if peer.hostname.is_empty() {
        info.hostname.clone()
    } else {
        peer.hostname.clone()
    };
    let platform = if peer.platform.is_empty() {
        info.platform.clone()
    } else {
        peer.platform.clone()
    };
    json!({
        "id": peer.rid,
        "hash": if ab_personal { peer.rhash.clone() } else { String::new() },
        "password": if ab_personal { String::new() } else { password },
        "username": username,
        "hostname": hostname,
        "platform": platform,
        "alias": peer.alias,
        "tags": tags,
        "note": peer.note,
        "loginName": peer.login_name,
        "device_group_name": group_names.get(&peer.rid).cloned().unwrap_or_default(),
        "forceAlwaysRelay": "false",
        "rdpPort": "",
        "rdpUsername": "",
        "same_server": dev_info.contains_key(&peer.rid),
    })
}

/// views_pro._peer_payload
fn peer_payload(
    peer: &PeerRow,
    ab_personal: bool,
    group_names: &HashMap<String, String>,
    login_name: &str,
    dev_info: &HashMap<String, DevInfo>,
) -> Value {
    let rid = peer.rid.clone();
    let empty_info = DevInfo::default();
    let info = dev_info.get(&rid).unwrap_or(&empty_info);
    let username = if peer.username.is_empty() {
        info.username.clone()
    } else {
        peer.username.clone()
    };
    let hostname = if peer.hostname.is_empty() {
        info.hostname.clone()
    } else {
        peer.hostname.clone()
    };
    let platform = if peer.platform.is_empty() {
        info.platform.clone()
    } else {
        peer.platform.clone()
    };
    let user = if login_name.is_empty() {
        username.clone()
    } else {
        login_name.to_string()
    };
    let user_name = if !login_name.is_empty() {
        login_name.to_string()
    } else if !peer.login_name.is_empty() {
        peer.login_name.clone()
    } else {
        username.clone()
    };
    json!({
        "id": rid,
        "user": user,
        "user_name": user_name,
        "loginName": login_name,
        "device_group_name": group_names.get(&rid).cloned().unwrap_or_default(),
        "note": peer.note,
        "status": 1,
        "info": {
            "username": username,
            "device_name": hostname,
            "os": platform,
        },
        "hash": if ab_personal { peer.rhash.clone() } else { String::new() },
        "username": username,
        "hostname": hostname,
        "platform": platform,
        "alias": peer.alias,
        "tags": split_tags(&peer.tags),
    })
}

// ---------------------------------------------------------------------------
// 地址簿接口
// ---------------------------------------------------------------------------

/// POST /api/ab/personal -> {guid, name, owner, note, info, rule}
pub async fn ab_personal(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_personal_sync(&state, &ctx)).await
}

fn ab_personal_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let Some(ab) = services::ensure_personal_ab(&conn, &user) else {
        return server_error();
    };
    util::json_ok(json!({
        "guid": ab.guid,
        "name": ab.name,
        "owner": user.username,
        "note": ab.note,
        "info": ab.info,
        "rule": ab.rule,
    }))
}

/// POST /api/ab/settings -> {max_peer_one_ab}
pub async fn ab_settings(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_settings_sync(&state, &ctx)).await
}

fn ab_settings_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, _user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    util::json_ok(json!({ "max_peer_one_ab": 0 }))
}

/// POST /api/ab/shared/profiles -> {total, data:[profile]}
pub async fn ab_shared_profiles(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_shared_profiles_sync(&state, &ctx)).await
}

fn ab_shared_profiles_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (current, page_size) = page_params(&ctx.query, 100, 500);
    let mut ids: Vec<i64> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT a.id FROM api_addressbook a LEFT JOIN api_addressbookmember m ON m.ab_id = a.id AND m.user_id = ?1 WHERE a.is_personal = 0 AND (a.owner_id = ?1 OR (m.id IS NOT NULL AND a.rule > 0)) ORDER BY a.id",
    ) {
        if let Ok(rows) = stmt.query_map([user.id], |r| r.get::<_, i64>(0)) {
            ids = rows.filter_map(|r| r.ok()).collect();
        }
    }
    let total = ids.len() as i64;
    let start = ((current - 1) * page_size).max(0) as usize;
    let end = (start + page_size.max(0) as usize).min(ids.len());
    let mut data: Vec<Value> = Vec::new();
    if start < ids.len() {
        for id in &ids[start..end] {
            let Some(ab) = services::ab_by_id(&conn, *id) else {
                continue;
            };
            let rule = if user.is_admin || ab.owner_id == Some(user.id) {
                2
            } else {
                services::effective_permission(&conn, &user, &ab).min(2)
            };
            let owner_name = match ab.owner_id {
                Some(oid) => conn
                    .query_row(
                        "SELECT username FROM api_userprofile WHERE id = ?1",
                        [oid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                None => String::new(),
            };
            data.push(json!({
                "guid": ab.guid,
                "name": ab.name,
                "owner": owner_name,
                "note": ab.note,
                "info": ab.info,
                "rule": rule,
            }));
        }
    }
    util::json_ok(json!({ "total": total, "data": data }))
}

/// POST /api/ab/peers?current&pageSize&ab -> {total, data}
pub async fn ab_peers(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peers_sync(&state, &ctx)).await
}

fn ab_peers_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab_guid = ctx.q("ab");
    let ab = match services::get_addressbook(&conn, &user, &ab_guid, 1) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let (current, page_size) = page_params(&ctx.query, 100, 500);
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM api_addressbookpeer WHERE ab_id = ?1",
            [ab.id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let start = ((current - 1) * page_size).max(0);
    let mut peers: Vec<PeerRow> = Vec::new();
    {
        let sql = format!(
            "{} WHERE ab_id = ?1 ORDER BY id LIMIT ?2 OFFSET ?3",
            PEER_SELECT
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(params![ab.id, page_size, start], peer_from_row) {
                peers = rows.filter_map(|r| r.ok()).collect();
            }
        }
    }
    let group_names = device_group_names(&conn, &user, None);
    let dev_info = device_info_map(&conn, &user, None);
    let data: Vec<Value> = peers
        .iter()
        .map(|p| peer_json(state, p, ab.is_personal, &group_names, &dev_info))
        .collect();
    util::json_ok(json!({ "total": total, "data": data }))
}

/// POST /api/ab/tags/<guid> -> [ {name, color} ]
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
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 1) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let mut data: Vec<Value> = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT name, color FROM api_addressbooktag WHERE ab_id = ?1 ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map([ab.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        }) {
            for (name, color) in rows.filter_map(|r| r.ok()) {
                data.push(json!({ "name": name, "color": color_i64(color, &name) }));
            }
        }
    }
    util::json_ok(Value::Array(data))
}

/// POST /api/ab/peer/add/<guid>
pub async fn ab_peer_add(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peer_add_sync(&state, &ctx, guid)).await
}

fn ab_peer_add_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let data = ctx.dict_body();
    let rid = get_s(&data, "id").trim().to_string();
    if rid.is_empty() {
        return bad("缺少设备 ID");
    }
    match peer_by_rid(&conn, ab.id, &rid) {
        Some(mut peer) => {
            if let Err(e) = apply_peer_fields(state, &conn, &mut peer, &data, ab.is_personal) {
                eprintln!("address book peer update failed: {}", e);
                return server_error();
            }
            save_peer(&conn, &peer);
        }
        None => {
            let tags_val = data.get("tags").cloned().unwrap_or(Value::Null);
            let tags = services::prepare_peer_tags(&conn, ab.id, Some(&tags_val));
            let rhash = if ab.is_personal {
                get_s(&data, "hash")
            } else {
                String::new()
            };
            let password = if ab.is_personal {
                String::new()
            } else {
                match state.secrets.encrypt(&get_s(&data, "password")) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("address book peer password encrypt failed: {}", e);
                        return server_error();
                    }
                }
            };
            let t = fmt_dt(&now());
            let _ = conn.execute(
                "INSERT INTO api_addressbookpeer (rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at, ab_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)",
                params![
                    rid,
                    rhash,
                    password,
                    get_s(&data, "username"),
                    get_s(&data, "hostname"),
                    get_s(&data, "platform"),
                    get_s(&data, "alias"),
                    get_s(&data, "loginName"),
                    tags,
                    get_s(&data, "note"),
                    t,
                    ab.id
                ],
            );
        }
    }
    empty_ok()
}

/// PUT /api/ab/peer/update/<guid>
pub async fn ab_peer_update(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peer_update_sync(&state, &ctx, guid)).await
}

fn ab_peer_update_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let data = ctx.dict_body();
    let rid = get_s(&data, "id").trim().to_string();
    if rid.is_empty() {
        return bad_status(StatusCode::NOT_FOUND, "设备不存在");
    }
    let Some(mut peer) = peer_by_rid(&conn, ab.id, &rid) else {
        return bad_status(StatusCode::NOT_FOUND, "设备不存在");
    };
    if let Err(e) = apply_peer_fields(state, &conn, &mut peer, &data, ab.is_personal) {
        eprintln!("address book peer update failed: {}", e);
        return server_error();
    }
    save_peer(&conn, &peer);
    empty_ok()
}

/// DELETE /api/ab/peer/<guid>，body 是 id 数组。
pub async fn ab_peer_delete(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_peer_delete_sync(&state, &ctx, guid)).await
}

fn ab_peer_delete_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    if let Some(Value::Array(items)) = ctx.json_any() {
        for item in items {
            let rid = pystr(Some(&item));
            let _ = conn.execute(
                "DELETE FROM api_addressbookpeer WHERE ab_id = ?1 AND rid = ?2",
                params![ab.id, rid],
            );
        }
    }
    empty_ok()
}

/// POST /api/ab/tag/add/<guid>
pub async fn ab_tag_add(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tag_add_sync(&state, &ctx, guid)).await
}

fn ab_tag_add_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let data = ctx.dict_body();
    let name = get_s(&data, "name").trim().to_string();
    if name.is_empty() {
        return bad("缺少标签名");
    }
    if name.chars().count() > 64 {
        return bad("标签名过长");
    }
    if let Err(e) = services::add_tag(&conn, ab.id, &name, data.get("color")) {
        return sql_u16(e);
    }
    empty_ok()
}

/// PUT /api/ab/tag/rename/<guid>
pub async fn ab_tag_rename(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tag_rename_sync(&state, &ctx, guid)).await
}

fn ab_tag_rename_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let data = ctx.dict_body();
    let old = get_s(&data, "old").trim().to_string();
    let new = get_s(&data, "new").trim().to_string();
    if new.is_empty() {
        return bad("缺少标签名");
    }
    if new.chars().count() > 64 {
        return bad("标签名过长");
    }
    if let Err(e) = services::rename_tag(&conn, ab.id, &old, &new) {
        return sql_u16(e);
    }
    empty_ok()
}

/// PUT /api/ab/tag/update/<guid>
pub async fn ab_tag_update(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tag_update_sync(&state, &ctx, guid)).await
}

fn ab_tag_update_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    let data = ctx.dict_body();
    let name = get_s(&data, "name");
    if let Err(e) = services::update_tag_color(&conn, ab.id, &name, data.get("color")) {
        return sql_u16(e);
    }
    empty_ok()
}

/// DELETE /api/ab/tag/<guid>，body 是标签名数组。
pub async fn ab_tag_delete(
    State(state): State<Arc<AppState>>,
    Path(guid): Path<String>,
    req: Request,
) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || ab_tag_delete_sync(&state, &ctx, guid)).await
}

fn ab_tag_delete_sync(state: &AppState, ctx: &Ctx, guid: String) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let ab = match services::get_addressbook(&conn, &user, &guid, 2) {
        Ok(ab) => ab,
        Err(_) => return ab_not_found(),
    };
    if let Some(names) = ctx.json_any() {
        if names.is_array() {
            services::delete_tags(&conn, ab.id, Some(&names));
        }
    }
    empty_ok()
}

// ---------------------------------------------------------------------------
// 用户 / 设备 / 分组
// ---------------------------------------------------------------------------

/// GET /api/users?current&pageSize&accessible&status -> {total, data}
pub async fn client_users(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || client_users_sync(&state, &ctx)).await
}

fn client_users_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (current, page_size) = page_params(&ctx.query, 100, 500);
    let mut users = models::list_users(&conn);
    if !user.is_admin {
        let mut owner_ids: HashSet<i64> = HashSet::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT a.owner_id FROM api_addressbook a LEFT JOIN api_addressbookmember m ON m.ab_id = a.id AND m.user_id = ?1 WHERE (a.owner_id = ?1 OR (m.id IS NOT NULL AND a.rule > 0)) AND a.rule > 0 AND a.owner_id IS NOT NULL",
        ) {
            if let Ok(rows) = stmt.query_map([user.id], |r| r.get::<_, i64>(0)) {
                for oid in rows.filter_map(|r| r.ok()) {
                    owner_ids.insert(oid);
                }
            }
        }
        users.retain(|u| u.is_active && (u.id == user.id || owner_ids.contains(&u.id)));
    }
    let total = users.len() as i64;
    let start = ((current - 1) * page_size).max(0) as usize;
    let data: Vec<Value> = users
        .iter()
        .skip(start)
        .take(page_size.max(0) as usize)
        .map(|u| {
            if user.is_admin {
                u.client_json()
            } else {
                u.client_summary_json()
            }
        })
        .collect();
    util::json_ok(json!({ "total": total, "data": data }))
}

/// POST /api/peers/online {"ids": [...]} -> {onlines, offlines}
pub async fn peers_online(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || peers_online_sync(&state, &ctx)).await
}

fn peers_online_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let payload = ctx.json_any().unwrap_or(Value::Null);
    let ids_val = if payload.is_object() {
        payload.get("ids").cloned()
    } else {
        None
    };
    let raw_ids: Vec<Value> = match ids_val {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut clean: Vec<String> = Vec::new();
    for value in raw_ids.iter() {
        if value.is_null() {
            continue;
        }
        let rid = pystr(Some(value)).trim().to_string();
        if !rid.is_empty() && !seen.contains(&rid) {
            seen.insert(rid.clone());
            clean.push(rid);
        }
    }
    clean.truncate(500);
    let mut ids = clean;
    if !user.is_admin {
        let ab_ids = services::accessible_abs(&conn, &user);
        let mut visible: HashSet<String> = HashSet::new();
        if !ab_ids.is_empty() {
            let sql = format!(
                "SELECT DISTINCT rid FROM api_addressbookpeer WHERE ab_id IN ({})",
                in_placeholders(ab_ids.len())
            );
            let p: Vec<SqlValue> = ab_ids.iter().map(|i| int_val(*i)).collect();
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                    r.get::<_, String>(0)
                }) {
                    for r in rows.filter_map(|r| r.ok()) {
                        visible.insert(r);
                    }
                }
            }
        }
        for r in models::owned_rids(&conn, user.id) {
            visible.insert(r);
        }
        ids.retain(|r| visible.contains(r));
    }
    if ids.is_empty() {
        return util::json_ok(json!({ "onlines": [], "offlines": [] }));
    }
    let window = state.cfg.device_online_seconds;
    let cutoff = now() - time::Duration::seconds(window);
    let cutoff_text = fmt_dt(&cutoff);
    let mut online: HashSet<String> = HashSet::new();
    {
        let sql = format!(
            "SELECT DISTINCT rid FROM api_rustdesdevice WHERE rid IN ({}) AND update_time >= ?",
            in_placeholders(ids.len())
        );
        let mut p: Vec<SqlValue> = ids.iter().map(|s| text_val(s)).collect();
        p.push(text_val(&cutoff_text));
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                r.get::<_, String>(0)
            }) {
                for r in rows.filter_map(|r| r.ok()) {
                    online.insert(r);
                }
            }
        }
    }
    let onlines: Vec<String> = ids
        .iter()
        .filter(|x| online.contains(*x))
        .cloned()
        .collect();
    let offlines: Vec<String> = ids
        .iter()
        .filter(|x| !online.contains(*x))
        .cloned()
        .collect();
    util::json_ok(json!({ "onlines": onlines, "offlines": offlines }))
}

/// GET /api/peers?current&pageSize&accessible&status -> {total, data}
pub async fn peers(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || peers_sync(&state, &ctx)).await
}

fn peers_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (current, page_size) = page_params(&ctx.query, 100, 500);

    let ab_ids = services::accessible_abs(&conn, &user);

    // 地址簿联系人去重后的 rid，按首次出现（最小 id）排序。
    let mut ab_rids: Vec<String> = Vec::new();
    if !ab_ids.is_empty() {
        let sql = format!(
            "SELECT rid, MIN(id) AS first_id FROM api_addressbookpeer WHERE ab_id IN ({}) GROUP BY rid ORDER BY first_id",
            in_placeholders(ab_ids.len())
        );
        let p: Vec<SqlValue> = ab_ids.iter().map(|i| int_val(*i)).collect();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                r.get::<_, String>(0)
            }) {
                ab_rids = rows.filter_map(|r| r.ok()).collect();
            }
        }
    }
    let ab_total = ab_rids.len() as i64;

    // 设备表中排除已出现在可见地址簿里的 rid。
    let mut dev_rids: Vec<String> = Vec::new();
    let owned: Option<HashSet<String>> = if user.is_admin {
        None
    } else {
        Some(models::owned_rids(&conn, user.id).into_iter().collect())
    };
    {
        let mut p: Vec<SqlValue> = Vec::new();
        let mut where_parts: Vec<String> = Vec::new();
        if !ab_ids.is_empty() {
            let ph = in_placeholders(ab_ids.len());
            where_parts.push(format!(
                "NOT EXISTS (SELECT 1 FROM api_addressbookpeer ap WHERE ap.ab_id IN ({}) AND ap.rid = d.rid)",
                ph
            ));
            for i in &ab_ids {
                p.push(int_val(*i));
            }
        }
        if let Some(owned_set) = &owned {
            if owned_set.is_empty() {
                where_parts.push("1 = 0".to_string());
            } else {
                let ph = in_placeholders(owned_set.len());
                where_parts.push(format!("d.rid IN ({})", ph));
                for r in owned_set.iter() {
                    p.push(text_val(r));
                }
            }
        }
        let where_sql = if where_parts.is_empty() {
            "1 = 1".to_string()
        } else {
            where_parts.join(" AND ")
        };
        let sql = format!(
            "SELECT d.rid AS rid FROM api_rustdesdevice d WHERE {} GROUP BY d.rid ORDER BY MAX(d.update_time) DESC, MAX(d.id) DESC",
            where_sql
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                r.get::<_, String>(0)
            }) {
                dev_rids = rows.filter_map(|r| r.ok()).collect();
            }
        }
    }
    let dev_total = dev_rids.len() as i64;
    let total = ab_total + dev_total;
    let start = ((current - 1) * page_size).max(0) as usize;
    let page_size_usize = page_size.max(0) as usize;
    let mut page_rids: Vec<String> = Vec::new();
    if start < ab_rids.len() {
        let end = (start + page_size_usize).min(ab_rids.len());
        page_rids.extend_from_slice(&ab_rids[start..end]);
    }
    let remaining = page_size_usize.saturating_sub(page_rids.len());
    if remaining > 0 {
        let dev_start = start.saturating_sub(ab_rids.len());
        if dev_start < dev_rids.len() {
            let end = (dev_start + remaining).min(dev_rids.len());
            page_rids.extend_from_slice(&dev_rids[dev_start..end]);
        }
    }
    if page_rids.is_empty() {
        return util::json_ok(json!({ "total": total, "data": [] }));
    }

    let page_rid_set: HashSet<String> = page_rids.iter().cloned().collect();

    // 取当前页中地址簿联系人（同一 rid 取最小 id 的第一条）。
    let mut page_peers: HashMap<String, (PeerRow, bool, Option<String>)> = HashMap::new();
    let mut peer_order: Vec<String> = Vec::new();
    {
        let sql = format!(
            "SELECT p.id, p.ab_id, p.rid, p.rhash, p.password, p.username, p.hostname, p.platform, p.alias, p.login_name, p.tags, p.note, a.is_personal, u.username FROM api_addressbookpeer p JOIN api_addressbook a ON a.id = p.ab_id LEFT JOIN api_userprofile u ON u.id = a.owner_id WHERE p.ab_id IN ({}) AND p.rid IN ({}) ORDER BY p.id",
            in_placeholders(ab_ids.len()),
            in_placeholders(page_rids.len())
        );
        let mut p: Vec<SqlValue> = ab_ids.iter().map(|i| int_val(*i)).collect();
        p.extend(page_rids.iter().map(|s| text_val(s)));
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                let peer = peer_from_row(r)?;
                let personal = r.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0;
                let owner: Option<String> = r.get(13)?;
                Ok((peer, personal, owner))
            }) {
                for row in rows.filter_map(|r| r.ok()) {
                    let rid = row.0.rid.clone();
                    if let std::collections::hash_map::Entry::Vacant(slot) = page_peers.entry(rid) {
                        peer_order.push(slot.key().clone());
                        slot.insert(row);
                    }
                }
            }
        }
    }

    let group_names = device_group_names(&conn, &user, Some(&page_rid_set));

    let mut owner_by_rid: HashMap<String, String> = HashMap::new();
    for rid in peer_order.iter() {
        if let Some((_, _, Some(name))) = page_peers.get(rid) {
            if !name.is_empty() {
                owner_by_rid
                    .entry(rid.clone())
                    .or_insert_with(|| name.clone());
            }
        }
    }
    let uid_names: HashMap<String, String> = if user.is_admin {
        models::list_users(&conn)
            .into_iter()
            .map(|u| (u.id.to_string(), u.username))
            .collect()
    } else {
        let mut m = HashMap::new();
        m.insert(user.id.to_string(), user.username.clone());
        m
    };
    {
        let mut p: Vec<SqlValue> = page_rids.iter().map(|s| text_val(s)).collect();
        let sql = if user.is_admin {
            format!(
                "SELECT rid, uid FROM api_rustdeskpeer WHERE rid IN ({})",
                in_placeholders(page_rids.len())
            )
        } else {
            p.push(text_val(&user.id.to_string()));
            format!(
                "SELECT rid, uid FROM api_rustdeskpeer WHERE rid IN ({}) AND uid = ?",
                in_placeholders(page_rids.len())
            )
        };
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (rid, uid) in rows.filter_map(|r| r.ok()) {
                    if let Some(name) = uid_names.get(&uid) {
                        owner_by_rid.entry(rid).or_insert_with(|| name.clone());
                    }
                }
            }
        }
    }

    let dev_info = device_info_map(&conn, &user, Some(&page_rid_set));
    let mut page_devices: HashMap<String, (String, String, String, String)> = HashMap::new();
    {
        let sql = format!(
            "SELECT rid, os, hostname, username FROM api_rustdesdevice WHERE rid IN ({}) ORDER BY rid, update_time DESC, id DESC",
            in_placeholders(page_rids.len())
        );
        let p: Vec<SqlValue> = page_rids.iter().map(|s| text_val(s)).collect();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            }) {
                for (rid, os, hostname, username) in rows.filter_map(|r| r.ok()) {
                    page_devices
                        .entry(rid)
                        .or_insert((os, hostname, username, String::new()));
                }
            }
        }
    }

    let mut data: Vec<Value> = Vec::new();
    for rid in page_rids.iter() {
        if let Some((peer, personal, _)) = page_peers.get(rid) {
            let login_name = owner_by_rid.get(rid).cloned().unwrap_or_default();
            data.push(peer_payload(
                peer,
                *personal,
                &group_names,
                &login_name,
                &dev_info,
            ));
            continue;
        }
        let Some((os, hostname, username, _)) = page_devices.get(rid) else {
            continue;
        };
        let owner_name = owner_by_rid.get(rid).cloned().unwrap_or_default();
        let user_display = if !owner_name.is_empty() {
            owner_name.clone()
        } else if !username.is_empty() {
            username.clone()
        } else {
            String::new()
        };
        data.push(json!({
            "id": rid,
            "user": user_display,
            "user_name": user_display,
            "loginName": owner_name,
            "device_group_name": group_names.get(rid).cloned().unwrap_or_default(),
            "note": "",
            "status": 1,
            "info": {
                "username": username,
                "device_name": hostname,
                "os": os,
            },
            "hash": "",
            "password": "",
            "username": username,
            "hostname": hostname,
            "platform": platform_from_os(os),
            "alias": "",
            "tags": [],
        }));
    }
    util::json_ok(json!({ "total": total, "data": data }))
}

/// GET /api/device-group/accessible?current&pageSize -> {total, data}
pub async fn device_groups(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || device_groups_sync(&state, &ctx)).await
}

fn device_groups_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let (current, page_size) = page_params(&ctx.query, 100, 500);
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM api_devicegroup WHERE owner_id = ?1",
            [user.id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let start = ((current - 1) * page_size).max(0);
    let mut data: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT guid, name, note FROM api_devicegroup WHERE owner_id = ?1 ORDER BY id LIMIT ?2 OFFSET ?3") {
        if let Ok(rows) = stmt.query_map(params![user.id, page_size, start], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default()))
        }) {
            for (guid, name, note) in rows.filter_map(|r| r.ok()) {
                data.push(json!({ "guid": guid, "name": name, "note": note }));
            }
        }
    }
    util::json_ok(json!({ "total": total, "data": data }))
}

// ---------------------------------------------------------------------------
// 审计进行中连接
// ---------------------------------------------------------------------------

/// GET /api/audit/conn/active?id=&session_id=&conn_type= -> JSON 字符串 guid
pub async fn audit_active(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || audit_active_sync(&state, &ctx)).await
}

fn audit_active_sync(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::GET {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let Some((token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    let rid = ctx.q("id");
    let session_id = ctx.q("session_id");
    if rid.is_empty() {
        return util::json_ok(json!(""));
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let owned: HashSet<String> = if user.is_admin {
        HashSet::new()
    } else {
        models::owned_rids(&conn, user.id).into_iter().collect()
    };
    let can_manage_token_rid = can_manage_device(&conn, &user, &token.rid);
    let mut candidates: Vec<(i64, String, String)> = Vec::new();
    {
        let mut p: Vec<SqlValue> = vec![text_val(&rid)];
        let sql = if session_id.is_empty() {
            "SELECT id, rid, from_id FROM api_connlog WHERE rid = ? AND action = 'new' AND conn_end IS NULL ORDER BY id DESC".to_string()
        } else {
            p.push(text_val(&session_id));
            "SELECT id, rid, from_id FROM api_connlog WHERE rid = ? AND action = 'new' AND conn_end IS NULL AND session_id = ? ORDER BY id DESC".to_string()
        };
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) {
                candidates = rows.filter_map(|r| r.ok()).collect();
            }
        }
    }
    let mut found: Option<i64> = None;
    for (id, row_rid, from_id) in candidates {
        let visible = if user.is_admin {
            true
        } else {
            owned.contains(&row_rid)
                || owned.contains(&from_id)
                || (can_manage_token_rid && (row_rid == token.rid || from_id == token.rid))
        };
        if visible {
            found = Some(id);
            break;
        }
    }
    let text = match found {
        Some(id) => id.to_string(),
        None => String::new(),
    };
    util::json_ok(json!(text))
}

// ---------------------------------------------------------------------------
// 设备维护
// ---------------------------------------------------------------------------

/// Python _clean_display_name：空 → ""；超长或含控制字符 → Err(label)。
fn clean_display_name(v: Option<&Value>) -> Result<String, &'static str> {
    let name = or_empty_str(v).trim().to_string();
    if name.is_empty() {
        return Ok(String::new());
    }
    if name.chars().count() > 64 || name.chars().any(|ch| (ch as u32) < 32) {
        return Err("invalid");
    }
    Ok(name)
}

fn first_or_create_ab(conn: &Connection, owner_id: i64, name: &str) -> Option<Ab> {
    let lookup = "SELECT id FROM api_addressbook WHERE owner_id = ?1 AND name = ?2 AND is_personal = 0 ORDER BY id LIMIT 1";
    if let Some(id) = conn
        .query_row(lookup, params![owner_id, name], |r| r.get::<_, i64>(0))
        .optional()
        .ok()
        .flatten()
    {
        return services::ab_by_id(conn, id);
    }
    let t = fmt_dt(&now());
    let guid = services::new_guid();
    let res = conn.execute(
        "INSERT INTO api_addressbook (guid, name, note, info, rule, is_personal, created_at, updated_at, owner_id) VALUES (?1, ?2, '', '', 2, 0, ?3, ?3, ?4)",
        params![guid, name, t, owner_id],
    );
    if res.is_err() {
        let id: Option<i64> = conn
            .query_row(lookup, params![owner_id, name], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        return id.and_then(|i| services::ab_by_id(conn, i));
    }
    services::ab_by_id(conn, conn.last_insert_rowid())
}

fn first_or_create_group(conn: &Connection, owner_id: i64, name: &str) -> Option<i64> {
    let lookup =
        "SELECT id FROM api_devicegroup WHERE owner_id = ?1 AND name = ?2 ORDER BY id LIMIT 1";
    if let Some(id) = conn
        .query_row(lookup, params![owner_id, name], |r| r.get::<_, i64>(0))
        .optional()
        .ok()
        .flatten()
    {
        return Some(id);
    }
    let t = fmt_dt(&now());
    let guid = services::new_guid();
    let res = conn.execute(
        "INSERT INTO api_devicegroup (guid, name, note, created_at, updated_at, owner_id) VALUES (?1, ?2, '', ?3, ?3, ?4)",
        params![guid, name, t, owner_id],
    );
    if res.is_err() {
        return conn
            .query_row(lookup, params![owner_id, name], |r| r.get::<_, i64>(0))
            .optional()
            .ok()
            .flatten();
    }
    Some(conn.last_insert_rowid())
}

/// POST /api/devices/cli：把当前设备分配到用户/地址簿/分组。
pub async fn devices_cli(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || devices_cli_sync(&state, &ctx)).await
}

fn devices_cli_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((_token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    if ctx.method != Method::POST {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let data = ctx.dict_body();
    let rid = get_s(&data, "id").trim().to_string();
    if rid.is_empty() {
        return bad("missing id");
    }
    let rename = py_truthy(data.get("device_name")) || py_truthy(data.get("device_username"));
    if !can_manage_device(&conn, &user, &rid) {
        return bad_status(StatusCode::FORBIDDEN, "没有修改该设备的权限");
    }

    let mut owner = user.clone();
    let user_name = get_s(&data, "user_name").trim().to_string();
    if !user_name.is_empty() && user.is_admin {
        if let Some(u) = models::get_user_by_username(&conn, &user_name) {
            owner = u;
        }
    }

    let ab_name = match clean_display_name(data.get("address_book_name")) {
        Ok(v) => v,
        Err(_) => return bad("地址簿名称不合法"),
    };
    let group_name = match clean_display_name(data.get("device_group_name")) {
        Ok(v) => v,
        Err(_) => return bad("分组名称不合法"),
    };
    let raw_password = or_empty_str(data.get("address_book_password"))
        .trim()
        .to_string();
    if raw_password.chars().count() > 128 {
        return bad("地址簿密码过长");
    }

    if !ab_name.is_empty() {
        if let Some(ab) = first_or_create_ab(&conn, owner.id, &ab_name) {
            let t = fmt_dt(&now());
            let mut peer = match peer_by_rid(&conn, ab.id, &rid) {
                Some(p) => p,
                None => {
                    let _ = conn.execute(
                        "INSERT INTO api_addressbookpeer (rid, rhash, password, username, hostname, platform, alias, login_name, tags, note, created_at, updated_at, ab_id) VALUES (?1, '', '', '', '', '', '', '', '', '', ?2, ?2, ?3)",
                        params![rid, t, ab.id],
                    );
                    PeerRow {
                        id: conn.last_insert_rowid(),
                        ab_id: ab.id,
                        rid: rid.clone(),
                        ..Default::default()
                    }
                }
            };
            let tag = get_s(&data, "address_book_tag").trim().to_string();
            if !tag.is_empty() {
                let tag60 = truncate_chars(&tag, 60);
                let _ = services::add_tag(&conn, ab.id, &tag60, None);
                let mut existing =
                    services::normalize_tag_names(Some(&Value::String(peer.tags.clone())));
                if !existing.iter().any(|n| n == &tag60) {
                    existing.push(tag60.clone());
                }
                let arr = Value::Array(existing.iter().map(|s| Value::String(s.clone())).collect());
                peer.tags = services::prepare_peer_tags(&conn, ab.id, Some(&arr));
            }
            if py_truthy(data.get("address_book_alias")) {
                peer.alias = truncate_chars(&pystr(data.get("address_book_alias")), 30);
            }
            if !raw_password.is_empty() {
                match state.secrets.encrypt(&truncate_chars(&raw_password, 128)) {
                    Ok(v) => peer.password = v,
                    Err(e) => {
                        eprintln!("legacy peer password encrypt failed: {}", e);
                        return server_error();
                    }
                }
            }
            if py_truthy(data.get("address_book_note")) {
                peer.note = pystr(data.get("address_book_note"));
            }
            save_peer(&conn, &peer);
        }
    }

    if !group_name.is_empty() {
        if let Some(group_id) = first_or_create_group(&conn, owner.id, &group_name) {
            let t = fmt_dt(&now());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO api_devicegrouppeer (rid, created_at, group_id) VALUES (?1, ?2, ?3)",
                params![rid, t, group_id],
            );
        }
    }

    if rename {
        let dev: Option<(i64, String, String)> = conn
            .query_row(
                "SELECT id, hostname, username FROM api_rustdesdevice WHERE rid = ?1 ORDER BY update_time DESC, id DESC LIMIT 1",
                [&rid],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ))
                },
            )
            .optional()
            .ok()
            .flatten();
        if let Some((id, mut hostname, mut username)) = dev {
            if py_truthy(data.get("device_name")) {
                hostname = truncate_chars(&pystr(data.get("device_name")), 100);
            }
            if py_truthy(data.get("device_username")) {
                username = truncate_chars(&pystr(data.get("device_username")), 100);
            }
            let _ = conn.execute(
                "UPDATE api_rustdesdevice SET hostname = ?1, username = ?2 WHERE id = ?3",
                params![hostname, username, id],
            );
        }
    }

    empty_ok()
}

/// POST /api/devices/deploy body {id, uuid, pk} -> {result: OK}
pub async fn devices_deploy(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = into_ctx(&state, req).await;
    let state = state.clone();
    crate::util::blocking(move || devices_deploy_sync(&state, &ctx)).await
}

fn devices_deploy_sync(state: &AppState, ctx: &Ctx) -> Response {
    let Some((token, user)) = authenticate_client(state, &ctx.headers, true) else {
        return unauthorized();
    };
    if ctx.method != Method::POST {
        return util::empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let Ok(conn) = state.pool.get() else {
        return server_error();
    };
    let data = ctx.dict_body();
    let rid = get_s(&data, "id").trim().to_string();
    let uuid_str = get_s(&data, "uuid").trim().to_string();
    let pk = get_s(&data, "pk").trim().to_string();
    if rid.is_empty()
        || uuid_str.is_empty()
        || pk.is_empty()
        || rid.chars().count() > 60
        || uuid_str.chars().count() > 100
    {
        return util::json_ok(json!({ "result": "INVALID_INPUT" }));
    }
    if !user.is_admin {
        if token.uuid != uuid_str {
            return util::json_ok(json!({ "result": "NOT_ENABLED" }));
        }
        if !can_manage_device(&conn, &user, &token.rid) {
            return util::json_ok(json!({ "result": "NOT_ENABLED" }));
        }
        if token.rid != rid && !can_manage_device(&conn, &user, &token.rid) {
            return util::json_ok(json!({ "result": "NOT_ENABLED" }));
        }
        if rid != token.rid && device_is_assigned(&conn, &rid) {
            return util::json_ok(json!({ "result": "NOT_ENABLED" }));
        }
    }
    if device_is_assigned(&conn, &rid) && !can_manage_device(&conn, &user, &rid) {
        return util::json_ok(json!({ "result": "NOT_ENABLED" }));
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_rustdesdevice WHERE rid = ?1 AND uuid <> ?2 ORDER BY id LIMIT 1",
            params![rid, uuid_str],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if exists.is_some() {
        return util::json_ok(json!({ "result": "ID_TAKEN" }));
    }
    let dev: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_rustdesdevice WHERE rid = ?1 AND uuid = ?2 ORDER BY id LIMIT 1",
            params![rid, uuid_str],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if dev.is_none() {
        let t = fmt_dt(&now());
        let _ = conn.execute(
            "INSERT INTO api_rustdesdevice (rid, cpu, hostname, memory, os, uuid, username, version, create_time, update_time, reregister_until, pending_at, pending_uuid) VALUES (?1, '', '', '', '', ?2, '', '', ?3, ?3, NULL, NULL, '')",
            params![rid, uuid_str, t],
        );
    }
    util::json_ok(json!({ "result": "OK" }))
}
