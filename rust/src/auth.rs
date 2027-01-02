//! 客户端 Bearer 令牌、控制台会话与 Cookie 解析。

use crate::crypto::{derive_web_token, generate_token, hash_token};
use crate::models::{get_user, User};
use crate::state::AppState;
use crate::util::{now, LocalDateTime};
use axum::http::{header, HeaderMap, Method};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use time::Duration;

pub const TOKEN_LENGTH: usize = 43;
pub const WEB_TOKEN_UUID: &str = "web-session";

pub fn bearer_value(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();
    if raw.is_empty() {
        return String::new();
    }
    let mut it = raw.splitn(2, char::is_whitespace);
    let scheme = it.next().unwrap_or("");
    let rest = it.next().unwrap_or("").trim().to_string();
    if !scheme.eq_ignore_ascii_case("bearer") {
        return String::new();
    }
    rest
}

pub fn cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for val in headers.get_all(header::COOKIE).iter() {
        let Ok(text) = val.to_str() else { continue };
        for part in text.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim().to_string();
                // 原 Python 版 的 SimpleCookie 同名 cookie 后者覆盖前者（last wins）。
                if k.is_empty() {
                    continue;
                }
                out.insert(k, v.trim().to_string());
            }
        }
    }
    out
}

#[derive(Clone)]
pub struct ClientToken {
    pub id: i64,
    pub uid: String,
    pub rid: String,
    pub uuid: String,
    pub expires_at: Option<String>,
    pub plain: String,
}

impl std::fmt::Debug for ClientToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientToken")
            .field("id", &self.id)
            .field("uid", &self.uid)
            .field("rid", &self.rid)
            .field("uuid", &self.uuid)
            .field("expires_at", &self.expires_at)
            .field("plain", &"<redacted>")
            .finish()
    }
}

/// client_auth.issue_token：按 (uid, rid) upsert，只保存哈希。
pub fn issue_token(
    conn: &Connection,
    user: &User,
    rid: &str,
    uuid: &str,
    ttl_seconds: i64,
    expires_at: Option<LocalDateTime>,
    token_value: Option<&str>,
) -> Result<(String, i64), String> {
    let value = match token_value {
        Some(v) => v.to_string(),
        None => generate_token(),
    };
    if value.chars().count() != TOKEN_LENGTH {
        return Err("client token must be 43 characters".to_string());
    }
    let t = now();
    let mut expires = t + Duration::seconds(ttl_seconds);
    if let Some(limit) = expires_at {
        if limit < expires {
            expires = limit;
        }
    }
    let floor = t + Duration::seconds(1);
    if expires < floor {
        expires = floor;
    }
    let digest = hash_token(&value);
    let username = crate::util::truncate_chars(&user.username, 20);
    let uid_text = user.id.to_string();
    // 对齐 原 Python 版 update_or_create：同 (uid, rid) 只保留一行，并发登录不会撞唯一索引。
    conn.execute(
        "INSERT INTO api_rustdesktoken (username, rid, uid, uuid, access_token, create_time, expires_at, token_hash) VALUES (?1, ?2, ?3, ?4, '', ?5, ?6, ?7)
         ON CONFLICT(uid, rid) DO UPDATE SET access_token = '', token_hash = excluded.token_hash, username = excluded.username, uuid = excluded.uuid, expires_at = excluded.expires_at, create_time = excluded.create_time",
        params![username, rid, uid_text, uuid, crate::util::fmt_dt(&t), crate::util::fmt_dt(&expires), digest],
    )
    .map_err(|e| e.to_string())?;
    let id: i64 = conn
        .query_row(
            "SELECT id FROM api_rustdesktoken WHERE uid = ?1 AND rid = ?2",
            params![uid_text, rid],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok((value, id))
}

/// 计算滑动续期后的过期时间：不超过「签发时间 + 绝对有效期」。
/// 返回 None 表示该令牌已达绝对上限，不再续期（让它按当前的 expires_at 自然过期）。
pub fn renewal_expiry(
    now: LocalDateTime,
    created: Option<LocalDateTime>,
    ttl_seconds: i64,
    absolute_ttl_seconds: i64,
) -> Option<LocalDateTime> {
    let candidate = now + Duration::seconds(ttl_seconds.max(1));
    if absolute_ttl_seconds <= 0 {
        return Some(candidate);
    }
    let Some(created) = created else {
        // 老行没有签发时间：不设上限，保持原行为。
        return Some(candidate);
    };
    let cap = created + Duration::seconds(absolute_ttl_seconds);
    if now >= cap {
        return None;
    }
    Some(candidate.min(cap))
}

type TokenRow = (i64, String, String, String, Option<String>, Option<String>);

/// client_auth.authenticate_client
pub fn authenticate_client(
    state: &AppState,
    headers: &HeaderMap,
    renew: bool,
) -> Option<(ClientToken, User)> {
    let value = bearer_value(headers);
    if value.chars().count() != TOKEN_LENGTH {
        return None;
    }
    let conn = state.pool.get().ok()?;
    let t = now();
    let digest = hash_token(&value);
    let mut row: Option<TokenRow> = conn
        .query_row(
            "SELECT id, uid, rid, uuid, expires_at, create_time FROM api_rustdesktoken WHERE expires_at > ?1 AND token_hash = ?2 LIMIT 1",
            params![crate::util::fmt_dt(&t), digest],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    if row.is_none() {
        // 兼容尚未转哈希的旧行：命中后就地转哈希。
        row = conn
            .query_row(
                "SELECT id, uid, rid, uuid, expires_at, create_time FROM api_rustdesktoken WHERE expires_at > ?1 AND access_token = ?2 LIMIT 1",
                params![crate::util::fmt_dt(&t), value],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten();
        if let Some((id, _, _, _, _, _)) = &row {
            let _ = conn.execute(
                "UPDATE api_rustdesktoken SET token_hash = ?1, access_token = '' WHERE id = ?2",
                params![digest, id],
            );
        }
    }
    let (id, uid, rid, uuid, expires_at, create_time) = row?;
    let user_id: i64 = uid.parse().ok()?;
    let user = get_user(&conn, user_id)?;
    if !user.is_active {
        return None;
    }
    if renew && uuid != WEB_TOKEN_UUID {
        let renew_before = t + Duration::seconds(state.cfg.heartbeat_token_refresh_seconds);
        if let Some(exp_text) = &expires_at {
            if let Some(exp) = crate::util::parse_dt(exp_text) {
                if exp < renew_before {
                    let created = create_time.as_deref().and_then(crate::util::parse_dt);
                    if let Some(new_exp) = renewal_expiry(
                        t,
                        created,
                        state.cfg.token_ttl_seconds,
                        state.cfg.token_absolute_ttl_seconds,
                    ) {
                        let _ = conn.execute(
                            "UPDATE api_rustdesktoken SET expires_at = ?1 WHERE id = ?2 AND expires_at = ?3",
                            params![crate::util::fmt_dt(&new_exp), id, exp_text],
                        );
                    }
                }
            }
        }
    }
    Some((
        ClientToken {
            id,
            uid,
            rid,
            uuid,
            expires_at,
            plain: value,
        },
        user,
    ))
}

/// webclient.ensure_web_token 的派生值。
pub fn web_token_value(state: &AppState, session_key: &str) -> String {
    let material = if state.cfg.secret_encryption_key.is_empty() {
        state.cfg.secret_key.clone()
    } else {
        state.cfg.secret_encryption_key.clone()
    };
    derive_web_token(&material, session_key)
}

// ---------------------------------------------------------------------------
// 控制台会话
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Session {
    pub key: String,
    pub user_id: i64,
    pub csrf_token: String,
    pub expire_date: String,
    /// 建会话时的密码指纹；改密后其它会话失配即失效（对应 原 Python 版 的 _auth_user_hash）。
    pub auth_hash: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("key", &"<redacted>")
            .field("user_id", &self.user_id)
            .field("csrf_token", &"<redacted>")
            .field("expire_date", &self.expire_date)
            .field("auth_hash", &"<redacted>")
            .finish()
    }
}

/// 密码指纹：密码哈希（含随机盐）一旦变化就不同，用来让旧会话失效。
pub fn password_fingerprint(password_hash: &str) -> String {
    crate::crypto::sha256_hex(password_hash.as_bytes())
}

pub fn create_session(
    conn: &Connection,
    user_id: i64,
    age_seconds: i64,
) -> Result<Session, String> {
    let key = generate_token();
    let csrf = generate_token();
    let expire = now() + Duration::seconds(age_seconds);
    let expire_text = crate::util::fmt_dt(&expire);
    let password: String = conn
        .query_row(
            "SELECT password FROM api_userprofile WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let auth_hash = password_fingerprint(&password);
    conn.execute(
        "INSERT INTO rustdesk_session (session_key, user_id, csrf_token, data, expire_date, auth_hash) VALUES (?1, ?2, ?3, '{}', ?4, ?5)",
        params![key, user_id, csrf, expire_text, auth_hash],
    )
    .map_err(|e| e.to_string())?;
    Ok(Session {
        key,
        user_id,
        csrf_token: csrf,
        expire_date: expire_text,
        auth_hash,
    })
}

pub fn load_session(conn: &Connection, key: &str) -> Option<Session> {
    let t = crate::util::fmt_dt(&now());
    conn.query_row(
        "SELECT session_key, user_id, csrf_token, expire_date, auth_hash FROM rustdesk_session WHERE session_key = ?1 AND expire_date > ?2",
        params![key, t],
        |r| {
            Ok(Session {
                key: r.get(0)?,
                user_id: r.get(1)?,
                csrf_token: r.get(2)?,
                expire_date: r.get(3)?,
                auth_hash: r.get(4)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

pub fn delete_session(conn: &Connection, key: &str) {
    let _ = conn.execute(
        "DELETE FROM rustdesk_session WHERE session_key = ?1",
        params![key],
    );
}

pub fn session_from_headers(state: &AppState, headers: &HeaderMap) -> Option<Session> {
    let jar = cookies(headers);
    let key = jar.get("sessionid")?;
    if key.is_empty() {
        return None;
    }
    let conn = state.pool.get().ok()?;
    load_session(&conn, key)
}

/// 当前会话对应的有效用户（is_active 才认，和 原 Python 版 ModelBackend 一致）。
pub fn current_console_user(state: &AppState, headers: &HeaderMap) -> Option<(Session, User)> {
    let session = session_from_headers(state, headers)?;
    let conn = state.pool.get().ok()?;
    let user = get_user(&conn, session.user_id)?;
    if !user.is_active {
        return None;
    }
    // 改密/重置密码后旧会话的指纹失配，和 原 Python 版 的 _auth_user_hash 一样直接判未登录。
    if session.auth_hash != password_fingerprint(&user.password) {
        return None;
    }
    Some((session, user))
}

/// 控制台 CSRF 双提交校验：非安全方法要求 X-CSRFToken 与 csrftoken Cookie 一致，
/// 且该值与当前会话绑定的 csrf_token 一致（会话未建立时只校验 Cookie 双提交）。
pub fn csrf_valid(method: &Method, headers: &HeaderMap, session: Option<&Session>) -> bool {
    if matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    ) {
        return true;
    }
    let jar = cookies(headers);
    let cookie_token = jar.get("csrftoken").cloned().unwrap_or_default();
    let header_token = headers
        .get_all("x-csrftoken")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ")
        .trim()
        .to_string();
    if cookie_token.is_empty() || header_token.is_empty() {
        return false;
    }
    if !crate::crypto::constant_time_eq(cookie_token.as_bytes(), header_token.as_bytes()) {
        return false;
    }
    match session {
        Some(s) => {
            crate::crypto::constant_time_eq(cookie_token.as_bytes(), s.csrf_token.as_bytes())
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: i32, m: u32, d: u32) -> LocalDateTime {
        let month = time::Month::try_from(m as u8).unwrap();
        let date = time::Date::from_calendar_date(y, month, d as u8).unwrap();
        date.midnight()
    }

    #[test]
    fn renewal_expiry_respects_absolute_ttl() {
        let created = day(2027, 1, 1);
        let ttl = 30 * 86400;
        let abs = 90 * 86400;
        let early = created + Duration::days(10);
        assert_eq!(
            renewal_expiry(early, Some(created), ttl, abs),
            Some(early + Duration::seconds(ttl))
        );
        let late = created + Duration::days(80);
        assert_eq!(
            renewal_expiry(late, Some(created), ttl, abs),
            Some(created + Duration::seconds(abs))
        );
        let expired = created + Duration::days(90);
        assert_eq!(renewal_expiry(expired, Some(created), ttl, abs), None);
        assert_eq!(
            renewal_expiry(expired, Some(created), ttl, 0),
            Some(expired + Duration::seconds(ttl))
        );
        assert_eq!(
            renewal_expiry(expired, None, ttl, abs),
            Some(expired + Duration::seconds(ttl))
        );
    }
}
