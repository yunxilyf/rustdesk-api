//! 数据模型：UserProfile 与序列化。

use rusqlite::{params, Connection, Row};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub password: String,
    pub last_login: Option<String>,
    pub is_superuser: bool,
    pub username: String,
    pub rid: String,
    pub uuid: String,
    pub auto_login: bool,
    pub rtype: String,
    pub device_info: String,
    pub is_active: bool,
    pub is_admin: bool,
    pub avatar: String,
    pub display_name: String,
    pub email: String,
    pub note: String,
    pub status: Option<i64>,
    pub verifier: String,
}

pub const USER_COLUMNS: &str = "id, password, last_login, is_superuser, username, rid, uuid, autoLogin, rtype, deviceInfo, is_active, is_admin, avatar, display_name, email, note, status, verifier, oidc_subject";

impl User {
    pub fn from_row(row: &Row) -> rusqlite::Result<User> {
        Ok(User {
            id: row.get("id")?,
            password: row
                .get::<_, Option<String>>("password")?
                .unwrap_or_default(),
            last_login: row.get("last_login")?,
            is_superuser: row.get::<_, Option<i64>>("is_superuser")?.unwrap_or(0) != 0,
            username: row.get("username")?,
            rid: row.get::<_, Option<String>>("rid")?.unwrap_or_default(),
            uuid: row.get::<_, Option<String>>("uuid")?.unwrap_or_default(),
            auto_login: row.get::<_, Option<i64>>("autoLogin")?.unwrap_or(0) != 0,
            rtype: row.get::<_, Option<String>>("rtype")?.unwrap_or_default(),
            device_info: row
                .get::<_, Option<String>>("deviceInfo")?
                .unwrap_or_default(),
            is_active: row.get::<_, Option<i64>>("is_active")?.unwrap_or(1) != 0,
            is_admin: row.get::<_, Option<i64>>("is_admin")?.unwrap_or(0) != 0,
            avatar: row.get::<_, Option<String>>("avatar")?.unwrap_or_default(),
            display_name: row
                .get::<_, Option<String>>("display_name")?
                .unwrap_or_default(),
            email: row.get::<_, Option<String>>("email")?.unwrap_or_default(),
            note: row.get::<_, Option<String>>("note")?.unwrap_or_default(),
            status: row.get("status")?,
            verifier: row
                .get::<_, Option<String>>("verifier")?
                .unwrap_or_default(),
        })
    }

    /// 客户端登录/currentUser 响应的 user 字段（views_api._user_json）。
    pub fn client_json(&self) -> Value {
        json!({
            "name": self.username,
            "display_name": if self.display_name.is_empty() { self.username.clone() } else { self.display_name.clone() },
            "avatar": self.avatar,
            "email": self.email,
            "note": self.note,
            "verifier": self.verifier,
            "status": self.status.unwrap_or(1),
            "is_admin": self.is_admin,
        })
    }

    pub fn client_summary_json(&self) -> Value {
        json!({
            "name": self.username,
            "display_name": if self.display_name.is_empty() { self.username.clone() } else { self.display_name.clone() },
            "avatar": self.avatar,
            "email": "",
            "note": "",
            "verifier": "",
            "status": self.status.unwrap_or(1),
            "is_admin": false,
        })
    }

    /// console_api.user_json
    pub fn console_json(&self, with_count: bool, device_count: i64) -> Value {
        let mut data = json!({
            "id": self.id,
            "username": self.username,
            "display_name": self.display_name,
            "email": self.email,
            "avatar": self.avatar,
            "note": self.note,
            "is_admin": self.is_admin,
            "is_active": self.is_active,
            "status": self.status.unwrap_or(1),
        });
        if with_count {
            data["device_count"] = json!(device_count);
        }
        data
    }
}

pub fn get_user(conn: &Connection, id: i64) -> Option<User> {
    let sql = format!("SELECT {} FROM api_userprofile WHERE id = ?1", USER_COLUMNS);
    conn.query_row(&sql, [id], User::from_row).ok()
}

pub fn get_user_by_username(conn: &Connection, username: &str) -> Option<User> {
    let sql = format!(
        "SELECT {} FROM api_userprofile WHERE username = ?1",
        USER_COLUMNS
    );
    conn.query_row(&sql, [username], User::from_row).ok()
}

pub fn list_users(conn: &Connection) -> Vec<User> {
    let sql = format!("SELECT {} FROM api_userprofile ORDER BY id", USER_COLUMNS);
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = stmt.query_map([], User::from_row);
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(_) => vec![],
    }
}

pub fn count_users(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM api_userprofile", [], |r| r.get(0))
        .unwrap_or(0)
}

/// 用户列表分页：关键字（SQL LIKE 模式，ESCAPE '\\'）与分页下推到 SQL，
/// 语义对齐 Django 的 icontains（只折叠 ASCII 大小写）。
pub fn list_users_page(
    conn: &Connection,
    pat: Option<&str>,
    limit: i64,
    offset: i64,
) -> (i64, Vec<User>) {
    const FILTER: &str =
        "WHERE username LIKE ?1 ESCAPE '\\' OR display_name LIKE ?1 ESCAPE '\\' OR email LIKE ?1 ESCAPE '\\'";
    let (total, sql) = match pat {
        Some(p) => (
            conn.query_row(
                &format!("SELECT COUNT(*) FROM api_userprofile {FILTER}"),
                params![p],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0),
            format!(
                "SELECT {} FROM api_userprofile {FILTER} ORDER BY id LIMIT ?2 OFFSET ?3",
                USER_COLUMNS
            ),
        ),
        None => (
            count_users(conn),
            format!(
                "SELECT {} FROM api_userprofile ORDER BY id LIMIT ?1 OFFSET ?2",
                USER_COLUMNS
            ),
        ),
    };
    let mut users: Vec<User> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&sql) {
        let rows = match pat {
            Some(p) => stmt.query_map(params![p, limit, offset], User::from_row),
            None => stmt.query_map(params![limit, offset], User::from_row),
        };
        if let Ok(iter) = rows {
            users.extend(iter.filter_map(|r| r.ok()));
        }
    }
    (total, users)
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: i64,
    pub rid: String,
    pub cpu: String,
    pub hostname: String,
    pub memory: String,
    pub os: String,
    pub uuid: String,
    pub username: String,
    pub version: String,
    pub update_time: Option<String>,
    pub reregister_until: Option<String>,
}

pub const DEVICE_COLUMNS: &str = "id, rid, cpu, hostname, memory, os, uuid, username, version, create_time, update_time, reregister_until, pending_at, pending_uuid";

impl Device {
    pub fn from_row(row: &Row) -> rusqlite::Result<Device> {
        Ok(Device {
            id: row.get("id")?,
            rid: row.get("rid")?,
            cpu: row.get::<_, Option<String>>("cpu")?.unwrap_or_default(),
            hostname: row
                .get::<_, Option<String>>("hostname")?
                .unwrap_or_default(),
            memory: row.get::<_, Option<String>>("memory")?.unwrap_or_default(),
            os: row.get::<_, Option<String>>("os")?.unwrap_or_default(),
            uuid: row.get::<_, Option<String>>("uuid")?.unwrap_or_default(),
            username: row
                .get::<_, Option<String>>("username")?
                .unwrap_or_default(),
            version: row.get::<_, Option<String>>("version")?.unwrap_or_default(),
            update_time: row.get("update_time")?,
            reregister_until: row.get("reregister_until")?,
        })
    }
}

pub fn latest_device(conn: &Connection, rid: &str) -> Option<Device> {
    let sql = format!("SELECT {} FROM api_rustdesdevice WHERE rid = ?1 ORDER BY update_time DESC, id DESC LIMIT 1", DEVICE_COLUMNS);
    conn.query_row(&sql, [rid], Device::from_row).ok()
}

/// views_pro._platform_from_os
pub fn platform_from_os(os_name: &str) -> String {
    let s = os_name.trim();
    if s.is_empty() {
        return String::new();
    }
    let low = s.to_lowercase();
    if low.starts_with("windows") {
        return "Windows".to_string();
    }
    if low.contains("mac") || low.contains("darwin") {
        return "Mac OS".to_string();
    }
    if low.contains("android") {
        return "Android".to_string();
    }
    for k in [
        "linux", "ubuntu", "debian", "centos", "fedora", "arch", "suse", "red hat", "rocky", "alma",
    ] {
        if low.contains(k) {
            return "Linux".to_string();
        }
    }
    s.to_string()
}

/// 用户名下的 rid（RustDeskPeer.uid = str(user.id)）；管理员由调用方返回 None。
pub fn owned_rids(conn: &Connection, user_id: i64) -> Vec<String> {
    let uid = user_id.to_string();
    let mut stmt = match conn.prepare("SELECT rid FROM api_rustdeskpeer WHERE uid = ?1") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows = stmt.query_map([&uid], |r| r.get::<_, String>(0));
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(_) => vec![],
    }
}
