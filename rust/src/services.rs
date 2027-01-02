//! 地址簿领域服务（对应 api/addressbook_service.py）。

use crate::models::User;
use crate::tag_colors::normalize_color;
use crate::util::{now, truncate_chars};
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub fn new_guid() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[derive(Clone, Debug)]
pub struct Ab {
    pub id: i64,
    pub guid: String,
    pub name: String,
    pub note: String,
    pub info: String,
    pub rule: i64,
    pub is_personal: bool,
    pub owner_id: Option<i64>,
    pub updated_at: String,
}

const AB_COLUMNS: &str = "id, guid, name, note, info, rule, is_personal, owner_id, updated_at";

fn ab_from_row(r: &rusqlite::Row) -> rusqlite::Result<Ab> {
    Ok(Ab {
        id: r.get(0)?,
        guid: r.get(1)?,
        name: r.get(2)?,
        note: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        info: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        rule: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
        is_personal: r.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
        owner_id: r.get(7)?,
        updated_at: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
    })
}

pub fn ab_by_id(conn: &Connection, id: i64) -> Option<Ab> {
    let sql = format!("SELECT {} FROM api_addressbook WHERE id = ?1", AB_COLUMNS);
    conn.query_row(&sql, [id], ab_from_row)
        .optional()
        .ok()
        .flatten()
}

pub fn ab_by_guid(conn: &Connection, guid: &str) -> Option<Ab> {
    let sql = format!("SELECT {} FROM api_addressbook WHERE guid = ?1", AB_COLUMNS);
    conn.query_row(&sql, [guid], ab_from_row)
        .optional()
        .ok()
        .flatten()
}

/// 返回个人地址簿，不存在时创建。
pub fn ensure_personal_ab(conn: &Connection, user: &User) -> Option<Ab> {
    let sql = format!("SELECT {} FROM api_addressbook WHERE owner_id = ?1 AND is_personal = 1 ORDER BY id LIMIT 1", AB_COLUMNS);
    if let Some(ab) = conn
        .query_row(&sql, [user.id], ab_from_row)
        .optional()
        .ok()
        .flatten()
    {
        return Some(ab);
    }
    let t = crate::util::fmt_dt(&now());
    let name = truncate_chars(&format!("{} 的地址簿", user.username), 64);
    let guid = new_guid();
    let res = conn.execute(
        "INSERT INTO api_addressbook (guid, name, note, info, rule, is_personal, created_at, updated_at, owner_id) VALUES (?1, ?2, '', '', 0, 1, ?3, ?3, ?4)",
        params![guid, name, t, user.id],
    );
    if res.is_err() {
        // 并发下已被另一事务创建：重读。
        return conn
            .query_row(&sql, [user.id], ab_from_row)
            .optional()
            .ok()
            .flatten();
    }
    ab_by_id(conn, conn.last_insert_rowid())
}

pub fn effective_permission(conn: &Connection, user: &User, ab: &Ab) -> i64 {
    if user.is_admin || ab.owner_id == Some(user.id) {
        return 3;
    }
    if ab.rule <= 0 {
        return 0;
    }
    let member: Option<i64> = conn
        .query_row(
            "SELECT permission FROM api_addressbookmember WHERE ab_id = ?1 AND user_id = ?2 LIMIT 1",
            params![ab.id, user.id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match member {
        Some(p) => p.clamp(0, 3).min(ab.rule),
        None => 0,
    }
}

/// (ab, status)：404 不存在 / 403 无权限。
pub fn get_addressbook(conn: &Connection, user: &User, guid: &str, level: i64) -> Result<Ab, u16> {
    if guid.is_empty() {
        return ensure_personal_ab(conn, user).ok_or(404);
    }
    let ab = ab_by_guid(conn, guid).ok_or(404u16)?;
    if effective_permission(conn, user, &ab) < level {
        return Err(403);
    }
    Ok(ab)
}

/// 用户可读取的地址簿 id（含只读）。
/// 与 accessible_abs 相同的可见性，但一次取出完整行，避免列表逐行查询。
pub fn accessible_ab_rows(conn: &Connection, user: &User) -> Vec<Ab> {
    let sql = if user.is_admin {
        format!("SELECT {} FROM api_addressbook ORDER BY id", AB_COLUMNS)
    } else {
        format!(
            "SELECT {} FROM api_addressbook a WHERE a.id IN (SELECT a2.id FROM api_addressbook a2 LEFT JOIN api_addressbookmember m ON m.ab_id = a2.id AND m.user_id = ?2 WHERE a2.owner_id = ?1 OR (m.id IS NOT NULL AND a2.rule > 0)) ORDER BY a.id",
            AB_COLUMNS
        )
    };
    let mut out = Vec::new();
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return out,
    };
    if user.is_admin {
        if let Ok(rows) = stmt.query_map([], ab_from_row) {
            out.extend(rows.filter_map(|r| r.ok()));
        }
    } else if let Ok(rows) = stmt.query_map(params![user.id, user.id], ab_from_row) {
        out.extend(rows.filter_map(|r| r.ok()));
    }
    out
}

pub fn accessible_abs(conn: &Connection, user: &User) -> Vec<i64> {
    if user.is_admin {
        let mut stmt = match conn.prepare("SELECT id FROM api_addressbook ORDER BY id") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0));
        return rows
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
    }
    let mut stmt = match conn.prepare(
        "SELECT DISTINCT a.id FROM api_addressbook a LEFT JOIN api_addressbookmember m ON m.ab_id = a.id AND m.user_id = ?2 WHERE a.owner_id = ?1 OR (m.id IS NOT NULL AND a.rule > 0) ORDER BY a.id",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = stmt.query_map(params![user.id, user.id], |r| r.get::<_, i64>(0));
    rows.map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// normalize_tag_names：字符串按逗号拆，数组逐项；去重、非空、截 64 字符。
pub fn normalize_tag_names(value: Option<&Value>) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    match value {
        Some(Value::String(s)) => {
            for p in s.split(',') {
                parts.push(p.to_string());
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                parts.push(match item {
                    Value::String(s) => s.clone(),
                    Value::Null => "None".to_string(),
                    other => other.to_string(),
                });
            }
        }
        _ => {}
    }
    let mut names: Vec<String> = Vec::new();
    for part in parts {
        let name = truncate_chars(part.trim(), 64);
        if name.is_empty() || names.contains(&name) {
            continue;
        }
        names.push(name);
    }
    names
}

pub fn ensure_tag_rows(conn: &Connection, ab_id: i64, names: &[String]) {
    for name in names {
        let color = normalize_color(Some(&Value::from(0)), name);
        let _ = conn.execute(
            "INSERT OR IGNORE INTO api_addressbooktag (ab_id, name, color, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![ab_id, name, color, crate::util::fmt_dt(&now())],
        );
    }
}

pub fn prepare_peer_tags(conn: &Connection, ab_id: i64, value: Option<&Value>) -> String {
    let names = normalize_tag_names(value);
    ensure_tag_rows(conn, ab_id, &names);
    names.join(",")
}

fn clean_tag_name(name: &str) -> Result<String, (u16, String)> {
    let name = name.trim();
    if name.is_empty() {
        return Err((400, "缺少标签名".to_string()));
    }
    if name.chars().count() > 64 {
        return Err((400, "标签名过长".to_string()));
    }
    Ok(name.to_string())
}

pub fn add_tag(
    conn: &Connection,
    ab_id: i64,
    name: &str,
    color: Option<&Value>,
) -> Result<(), (u16, String)> {
    let name = clean_tag_name(name)?;
    let c = normalize_color(color, &name);
    // 对齐 原 Python 版 的 update_or_create：同名标签直接更新颜色，并发插入也不会撞唯一索引。
    conn.execute(
        "INSERT INTO api_addressbooktag (ab_id, name, color, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(ab_id, name) DO UPDATE SET color = excluded.color",
        params![ab_id, name, c, crate::util::fmt_dt(&now())],
    )
    .map(|_| ())
    .map_err(|_| (409u16, "标签名已存在".to_string()))
}

pub fn update_tag_color(
    conn: &Connection,
    ab_id: i64,
    name: &str,
    color: Option<&Value>,
) -> Result<(), (u16, String)> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbooktag WHERE ab_id = ?1 AND name = ?2",
            params![ab_id, name],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(id) = exists else {
        return Err((404, "标签不存在".to_string()));
    };
    let c = normalize_color(color, name);
    conn.execute(
        "UPDATE api_addressbooktag SET color = ?1 WHERE id = ?2",
        params![c, id],
    )
    .map_err(|e| (400u16, e.to_string()))?;
    Ok(())
}

pub fn rename_tag(
    conn: &Connection,
    ab_id: i64,
    old: &str,
    new: &str,
) -> Result<(), (u16, String)> {
    let old = clean_tag_name(old)?;
    let new = clean_tag_name(new)?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbooktag WHERE ab_id = ?1 AND name = ?2",
            params![ab_id, old],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(tag_id) = exists else {
        return Err((404, "标签不存在".to_string()));
    };
    if old == new {
        return Ok(());
    }
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM api_addressbooktag WHERE ab_id = ?1 AND name = ?2",
            params![ab_id, new],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if dup.is_some() {
        return Err((409, "标签名已存在".to_string()));
    }
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(_) => return Err((500u16, "服务器内部错误".to_string())),
    };
    tx.execute(
        "UPDATE api_addressbooktag SET name = ?1 WHERE id = ?2",
        params![new, tag_id],
    )
    .map_err(|_| (409u16, "标签名已存在".to_string()))?;
    // 同步所有联系人上的冗余标签列表。
    let peers: Vec<(i64, String)> = {
        let mut stmt =
            match conn.prepare("SELECT id, tags FROM api_addressbookpeer WHERE ab_id = ?1") {
                Ok(s) => s,
                Err(_) => return Ok(()),
            };
        let rows = stmt.query_map([ab_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        });
        rows.map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    };
    let t = crate::util::fmt_dt(&now());
    for (pid, tags) in peers {
        let names = normalize_tag_names(Some(&Value::from(tags.clone())));
        if !names.iter().any(|n| n == &old) {
            continue;
        }
        let updated: Vec<String> = names
            .into_iter()
            .map(|n| if n == old { new.clone() } else { n })
            .collect();
        let _ = tx.execute(
            "UPDATE api_addressbookpeer SET tags = ?1, updated_at = ?2 WHERE id = ?3",
            params![updated.join(","), t, pid],
        );
    }
    if tx.commit().is_err() {
        return Err((500u16, "服务器内部错误".to_string()));
    }
    Ok(())
}

/// 删除标签定义并从所有联系人上移除；返回删除的定义数。
pub fn delete_tags(conn: &Connection, ab_id: i64, names_value: Option<&Value>) -> i64 {
    let names = normalize_tag_names(names_value);
    if names.is_empty() {
        return 0;
    }
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(_) => return 0,
    };
    let mut deleted = 0i64;
    for name in &names {
        deleted += tx
            .execute(
                "DELETE FROM api_addressbooktag WHERE ab_id = ?1 AND name = ?2",
                params![ab_id, name],
            )
            .unwrap_or(0) as i64;
    }
    let peers: Vec<(i64, String)> = {
        let mut stmt =
            match conn.prepare("SELECT id, tags FROM api_addressbookpeer WHERE ab_id = ?1") {
                Ok(s) => s,
                Err(_) => return deleted,
            };
        let rows = stmt.query_map([ab_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        });
        rows.map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    };
    let t = crate::util::fmt_dt(&now());
    for (pid, tags) in peers {
        let current = normalize_tag_names(Some(&Value::from(tags.clone())));
        let remaining: Vec<String> = current
            .iter()
            .filter(|n| !names.contains(n))
            .cloned()
            .collect();
        if remaining.len() == current.len() {
            continue;
        }
        let _ = tx.execute(
            "UPDATE api_addressbookpeer SET tags = ?1, updated_at = ?2 WHERE id = ?3",
            params![remaining.join(","), t, pid],
        );
    }
    let _ = tx.commit();
    deleted
}
