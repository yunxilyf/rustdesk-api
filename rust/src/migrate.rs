//! 把原 Python 版（Django）遗留的库内表迁走：转换控制台会话并删除 Django 自有表。
//!
//! 只做一次性清理，不参与服务启动；由 `rustdesk-api migrate-legacy` 子命令触发。

use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 原 Python 版（Django）自有、Rust 版不再使用的表。
pub const LEGACY_TABLES: &[&str] = &[
    "django_session",
    "django_migrations",
    "django_admin_log",
    "django_content_type",
    "auth_permission",
    "auth_group",
    "auth_group_permissions",
    "auth_user",
    "auth_user_groups",
    "auth_user_user_permissions",
    "api_userprofile_groups",
    "api_userprofile_user_permissions",
];

#[derive(Debug, Clone)]
pub struct Options {
    /// 只检查不落库。
    pub dry_run: bool,
    /// 迁移前用 VACUUM INTO 备份到同目录。
    pub backup: bool,
    /// 把 django_session 里仍有效的登录态转成 rustdesk_session。
    pub sessions: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            backup: true,
            sessions: true,
        }
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub backup: Option<String>,
    pub sessions_found: usize,
    pub sessions_migrated: usize,
    pub sessions_skipped: usize,
    pub dropped: Vec<String>,
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

/// 库里现存的遗留表名（按 LEGACY_TABLES 顺序）。
pub fn legacy_tables_present(conn: &Connection) -> Vec<String> {
    LEGACY_TABLES
        .iter()
        .filter(|name| table_exists(conn, name))
        .map(|name| (*name).to_string())
        .collect()
}

/// 解码 Django 会话数据：`[.]base64url(zlib?(JSON)):时间戳:签名`，返回 payload JSON。
/// 前缀 `.` 表示 base64 正文经过 zlib 压缩（Django signing.dumps 的压缩标记）。
pub fn decode_session_data(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (body, marked_compressed) = match trimmed.strip_prefix('.') {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    let parts: Vec<&str> = body.rsplitn(3, ':').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut b64 = parts[2].to_string();
    while !b64.len().is_multiple_of(4) {
        b64.push('=');
    }
    let bytes = base64::engine::general_purpose::URL_SAFE
        .decode(b64.as_bytes())
        .ok()?;
    let payload = if marked_compressed || bytes.first() == Some(&0x78) {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(&bytes[..])
            .read_to_end(&mut out)
            .ok()?;
        out
    } else {
        bytes
    };
    let text = String::from_utf8(payload).ok()?;
    serde_json::from_str(&text).ok()
}

fn backup_path_for(db_path: &Path) -> PathBuf {
    let stamp = crate::util::now()
        .format(time::macros::format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .unwrap_or_default();
    let mut name = db_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("db.sqlite3"));
    name.push(format!(".bak-{}", stamp));
    db_path.with_file_name(name)
}

fn backup_db(db_path: &Path, conn: &Connection) -> Result<String, String> {
    let dest = backup_path_for(db_path);
    let literal = dest.to_string_lossy().replace('\'', "''");
    match conn.execute_batch(&format!("VACUUM INTO '{}'", literal)) {
        Ok(()) => Ok(dest.to_string_lossy().to_string()),
        Err(_) => {
            // VACUUM INTO 不可用（旧 SQLite 或存在活动事务）时退回文件复制。
            std::fs::copy(db_path, &dest).map_err(|e| format!("备份数据库失败：{}", e))?;
            Ok(dest.to_string_lossy().to_string())
        }
    }
}

/// 迁移一个数据库：备份 → 转会话 → 删遗留表。已无遗留表时直接返回空报告。
pub fn migrate(db_path: &Path, opts: &Options) -> Result<Report, String> {
    if !db_path.exists() {
        return Err(format!("数据库不存在：{}", db_path.display()));
    }
    let conn = Connection::open(db_path).map_err(|e| format!("打开数据库失败：{}", e))?;
    let _ = conn.busy_timeout(Duration::from_secs(20));
    // 遗留表之间存在外键（api_userprofile_groups → auth_group），删表时关掉外键检查。
    let _ = conn.execute_batch("PRAGMA foreign_keys=OFF;");
    let legacy = legacy_tables_present(&conn);
    let mut report = Report::default();
    if legacy.is_empty() {
        return Ok(report);
    }
    if opts.dry_run {
        report.sessions_found = if opts.sessions && table_exists(&conn, "django_session") {
            conn.query_row("SELECT COUNT(*) FROM django_session", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as usize
        } else {
            0
        };
        report.dropped = legacy;
        return Ok(report);
    }
    if opts.backup {
        report.backup = Some(backup_db(db_path, &conn)?);
    }
    crate::db::ensure_session_table(&conn)?;
    if opts.sessions && table_exists(&conn, "django_session") {
        migrate_sessions(&conn, &mut report)?;
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启事务失败：{}", e))?;
    for name in &legacy {
        tx.execute_batch(&format!("DROP TABLE IF EXISTS \"{}\"", name))
            .map_err(|e| format!("删除表 {} 失败：{}", name, e))?;
        report.dropped.push(name.clone());
    }
    tx.commit().map_err(|e| format!("提交失败：{}", e))?;
    Ok(report)
}

fn migrate_sessions(conn: &Connection, report: &mut Report) -> Result<(), String> {
    let now_text = crate::util::fmt_dt(&crate::util::now());
    let mut stmt = conn
        .prepare("SELECT session_key, session_data, expire_date FROM django_session")
        .map_err(|e| format!("读取会话失败：{}", e))?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| format!("读取会话失败：{}", e))?
        .filter_map(|r| r.ok())
        .collect();
    for (key, data, expire_raw) in rows {
        report.sessions_found += 1;
        let Some(payload) = decode_session_data(&data) else {
            report.sessions_skipped += 1;
            continue;
        };
        let user_id = payload
            .get("_auth_user_id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok());
        let Some(user_id) = user_id else {
            report.sessions_skipped += 1;
            continue;
        };
        // 过期时间：能解析就按本项目的存储格式重写，解析不了就保留原文本。
        let expire_text = crate::util::parse_dt(&expire_raw)
            .map(|d| crate::util::fmt_dt(&d))
            .unwrap_or_else(|| expire_raw.trim().to_string());
        if expire_text <= now_text {
            report.sessions_skipped += 1;
            continue;
        }
        let password: Option<(String,)> = conn
            .query_row(
                "SELECT password FROM api_userprofile WHERE id = ?1 AND is_active = 1",
                params![user_id],
                |r| Ok((r.get::<_, String>(0)?,)),
            )
            .optional()
            .map_err(|e| format!("查询用户失败：{}", e))?;
        let Some((password,)) = password else {
            report.sessions_skipped += 1;
            continue;
        };
        let csrf = payload
            .get("_csrf_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(crate::crypto::generate_token);
        let auth_hash = crate::auth::password_fingerprint(&password);
        conn.execute(
            "INSERT OR REPLACE INTO rustdesk_session (session_key, user_id, csrf_token, data, expire_date, auth_hash) VALUES (?1, ?2, ?3, '{}', ?4, ?5)",
            params![key, user_id, csrf, expire_text, auth_hash],
        )
        .map_err(|e| format!("写入会话失败：{}", e))?;
        report.sessions_migrated += 1;
    }
    Ok(())
}

/// 子命令入口：`rustdesk-api migrate-legacy [--db PATH] [--dry-run] [--no-backup] [--keep-sessions]`。
pub fn cli(args: &[String]) -> i32 {
    let mut db: Option<String> = None;
    let mut opts = Options::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = args.get(i + 1).cloned();
                i += 2;
            }
            "--dry-run" => {
                opts.dry_run = true;
                i += 1;
            }
            "--no-backup" => {
                opts.backup = false;
                i += 1;
            }
            "--keep-sessions" => {
                opts.sessions = false;
                i += 1;
            }
            other => {
                eprintln!("migrate-legacy: 未知参数 {}", other);
                return 2;
            }
        }
    }
    let db_path = match db {
        Some(p) => PathBuf::from(p),
        None => match crate::config::Config::load() {
            Ok(c) => c.db_path,
            Err(e) => {
                eprintln!("{}", e);
                return 1;
            }
        },
    };
    match migrate(&db_path, &opts) {
        Ok(report) => {
            if report.dropped.is_empty() && report.sessions_found == 0 {
                println!(
                    "数据库 {} 没有原 Python 版遗留表，无需迁移。",
                    db_path.display()
                );
                return 0;
            }
            if opts.dry_run {
                println!("[dry-run] 数据库：{}", db_path.display());
                println!(
                    "[dry-run] 将删除 {} 张表：{}",
                    report.dropped.len(),
                    report.dropped.join(", ")
                );
                println!(
                    "[dry-run] 将检查 {} 条 django_session 会话",
                    report.sessions_found
                );
                return 0;
            }
            if let Some(b) = &report.backup {
                println!("已备份数据库：{}", b);
            }
            if opts.sessions {
                println!(
                    "会话迁移：共 {} 条，迁移 {} 条，跳过 {} 条（过期、用户不存在或数据无法解析）",
                    report.sessions_found, report.sessions_migrated, report.sessions_skipped
                );
            }
            println!(
                "已删除 {} 张遗留表：{}",
                report.dropped.len(),
                report.dropped.join(", ")
            );
            println!("迁移完成。");
            0
        }
        Err(e) => {
            eprintln!("迁移失败：{}", e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use time::Duration as ChronoDuration;

    fn temp_db(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("migrate-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("db.sqlite3")
    }

    /// 构造 Django 会话数据：zlib + base64url 的 `json:时间戳:签名`。
    fn django_session_data(payload: &Value, compress: bool) -> String {
        let json = serde_json::to_string(payload).unwrap();
        let (prefix, raw) = if compress {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(json.as_bytes()).unwrap();
            (".", enc.finish().unwrap())
        } else {
            ("", json.into_bytes())
        };
        format!(
            "{}{}:1abcd:signature",
            prefix,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
        )
    }

    fn legacy_db(path: &Path, expire: &str) -> (String, String) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE api_userprofile (id INTEGER PRIMARY KEY, password TEXT NOT NULL, is_active BOOL NOT NULL);
             CREATE TABLE django_session (session_key TEXT PRIMARY KEY, session_data TEXT NOT NULL, expire_date TEXT NOT NULL);
             CREATE TABLE django_migrations (id INTEGER PRIMARY KEY, app TEXT NOT NULL);
             CREATE TABLE api_userprofile_groups (id INTEGER PRIMARY KEY, userprofile_id INTEGER, group_id INTEGER);
             CREATE TABLE rustdesk_cache (cache_key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO api_userprofile (id, password, is_active) VALUES (7, 'pbkdf2_sha256$1500000$salt$hash', 1);
             INSERT INTO api_userprofile_groups (userprofile_id, group_id) VALUES (7, 1);"
        )
        .unwrap();
        let payload = serde_json::json!({
            "_auth_user_id": "7",
            "_auth_user_backend": "django.contrib.auth.backends.ModelBackend",
            "_auth_user_hash": "deadbeef",
            "_csrf_token": "csrfsecretcsrfsecretcsrfsecret12"
        });
        let data = django_session_data(&payload, true);
        conn.execute(
            "INSERT INTO django_session (session_key, session_data, expire_date) VALUES (?1, ?2, ?3)",
            params!["sk-1", data, expire],
        )
        .unwrap();
        (data, "csrfsecretcsrfsecretcsrfsecret12".to_string())
    }

    #[test]
    fn decodes_django_session_payloads() {
        let payload = serde_json::json!({"_auth_user_id": "7", "_csrf_token": "abc"});
        for compress in [true, false] {
            let raw = django_session_data(&payload, compress);
            let decoded = decode_session_data(&raw).unwrap();
            assert_eq!(decoded["_auth_user_id"], "7");
            assert_eq!(decoded["_csrf_token"], "abc");
        }
        assert!(decode_session_data("").is_none());
        assert!(decode_session_data("not-base64!!").is_none());
    }

    #[test]
    fn migrates_sessions_and_drops_legacy_tables() {
        let path = temp_db("full");
        let expire = crate::util::fmt_dt(&(crate::util::now() + ChronoDuration::hours(2)));
        let (_data, csrf) = legacy_db(&path, &expire);
        let report = migrate(
            &path,
            &Options {
                dry_run: false,
                backup: true,
                sessions: true,
            },
        )
        .unwrap();
        assert!(report
            .backup
            .as_ref()
            .is_some_and(|b| Path::new(b).exists()));
        assert_eq!(report.sessions_found, 1);
        assert_eq!(report.sessions_migrated, 1);
        assert_eq!(report.sessions_skipped, 0);
        assert!(report.dropped.iter().any(|n| n == "django_session"));
        assert!(report.dropped.iter().any(|n| n == "api_userprofile_groups"));
        // rustdesk_cache 与 Python 版 Django DatabaseCache 结构一致，Rust 版继续使用它（共享缓存数据），不能删。
        assert!(!report.dropped.iter().any(|n| n == "rustdesk_cache"));
        let conn = Connection::open(&path).unwrap();
        assert!(legacy_tables_present(&conn).is_empty());
        let (uid, csrf_token, auth_hash, expire_text): (i64, String, String, String) = conn
            .query_row(
                "SELECT user_id, csrf_token, auth_hash, expire_date FROM rustdesk_session WHERE session_key = 'sk-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(uid, 7);
        assert_eq!(csrf_token, csrf);
        assert_eq!(
            auth_hash,
            crate::auth::password_fingerprint("pbkdf2_sha256$1500000$salt$hash")
        );
        assert_eq!(expire_text, expire);
        // 迁移过一遍后再跑：无事可做。
        let again = migrate(&path, &Options::default()).unwrap();
        assert!(again.dropped.is_empty());
        assert_eq!(again.sessions_found, 0);
    }

    #[test]
    fn dry_run_changes_nothing() {
        let path = temp_db("dry");
        let expire = crate::util::fmt_dt(&(crate::util::now() + ChronoDuration::hours(2)));
        legacy_db(&path, &expire);
        let report = migrate(
            &path,
            &Options {
                dry_run: true,
                backup: true,
                sessions: true,
            },
        )
        .unwrap();
        assert_eq!(report.sessions_found, 1);
        assert!(report.backup.is_none());
        assert!(report.dropped.iter().any(|n| n == "django_session"));
        let conn = Connection::open(&path).unwrap();
        assert!(!legacy_tables_present(&conn).is_empty());
        let has_session_table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rustdesk_session'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_session_table, 0);
    }

    #[test]
    fn skips_expired_or_unknown_sessions() {
        let path = temp_db("skip");
        let expire = crate::util::fmt_dt(&(crate::util::now() - ChronoDuration::hours(1)));
        legacy_db(&path, &expire);
        let report = migrate(
            &path,
            &Options {
                dry_run: false,
                backup: false,
                sessions: true,
            },
        )
        .unwrap();
        assert_eq!(report.sessions_found, 1);
        assert_eq!(report.sessions_migrated, 0);
        assert_eq!(report.sessions_skipped, 1);
        assert!(legacy_tables_present(&Connection::open(&path).unwrap()).is_empty());
    }
}
