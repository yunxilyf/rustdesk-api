//! SQLite 连接池与建库（v1.x 表结构原地复用）。

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;
use std::path::Path;

const BOOTSTRAP_SCHEMA: &str = include_str!("../schema_v1.sql");

pub fn init_pool(db_path: &Path) -> Result<Pool<SqliteConnectionManager>, String> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create db dir: {}", e))?;
    }
    // 文件不存在、0 字节或库里一张表都没有，都按新库建表（对齐 Python migrate 的效果）。
    let fresh = !db_path.exists()
        || std::fs::metadata(db_path)
            .map(|m| m.len() == 0)
            .unwrap_or(false);
    // with_init 的回调要求 'static，闭包必须自己持有路径（不能借用 db_path）。
    #[cfg(unix)]
    let db_file = db_path.to_path_buf();
    let manager = SqliteConnectionManager::file(db_path).with_init(move |c| {
        c.busy_timeout(std::time::Duration::from_secs(20))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
        )?;
        #[cfg(unix)]
        {
            // 库文件与 WAL/SHM 只允许属主读写（会话表含会话密钥与 CSRF 令牌）。
            use std::os::unix::fs::PermissionsExt;
            let side = |suffix: &str| {
                let mut name = db_file.as_os_str().to_os_string();
                name.push(suffix);
                std::path::PathBuf::from(name)
            };
            for path in [db_file.clone(), side("-wal"), side("-shm")] {
                if let Ok(meta) = std::fs::metadata(&path) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o600);
                    let _ = std::fs::set_permissions(&path, perms);
                }
            }
        }
        Ok(())
    });
    let pool = Pool::builder()
        .max_size(8)
        .build(manager)
        .map_err(|e| format!("db pool: {}", e))?;
    {
        let conn = pool.get().map_err(|e| format!("db conn: {}", e))?;
        let table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if fresh || table_count == 0 {
            conn.execute_batch(BOOTSTRAP_SCHEMA)
                .map_err(|e| format!("bootstrap schema: {}", e))?;
        }
        ensure_v2_tables(&conn)?;
        let legacy = crate::migrate::legacy_tables_present(&conn);
        if !legacy.is_empty() {
            eprintln!(
                "[rustdesk-api] 检测到原 Python 版遗留表：{}；可运行 `rustdesk-api migrate-legacy` 清理（不影响当前运行）",
                legacy.join(", ")
            );
        }
    }
    Ok(pool)
}

fn ensure_v2_tables(conn: &Connection) -> Result<(), String> {
    ensure_session_table(conn)?;
    ensure_cache_table(conn)?;
    // 原 Python 版 unique_together / UniqueConstraint 的等价约束（INSERT OR IGNORE 依赖它们）
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS uniq_ab_member ON api_addressbookmember (ab_id, user_id);
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_ab_tag ON api_addressbooktag (ab_id, name);
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_ab_peer ON api_addressbookpeer (ab_id, rid);
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_group_peer ON api_devicegrouppeer (group_id, rid);
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_personal_ab_owner ON api_addressbook (owner_id) WHERE is_personal = 1;
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_shared_ab_owner_name ON api_addressbook (owner_id, name) WHERE is_personal = 0;
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_shared_ab_global_name ON api_addressbook (name) WHERE is_personal = 0 AND owner_id IS NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS uniq_device_group_global_name ON api_devicegroup (name) WHERE owner_id IS NULL;
        -- 与 Python 迁移 0010 / 0021 对齐的普通索引（老库补建；新库 schema_v1.sql 已含）
        CREATE INDEX IF NOT EXISTS idx_conn_rid_start ON api_connlog (rid, conn_start);
        CREATE INDEX IF NOT EXISTS idx_conn_start ON api_connlog (conn_start);
        CREATE INDEX IF NOT EXISTS idx_file_user_time ON api_filelog (user_id, logged_at);
        CREATE INDEX IF NOT EXISTS idx_device_rid_uuid ON api_rustdesdevice (rid, uuid);
        CREATE INDEX IF NOT EXISTS idx_device_rid_update_time ON api_rustdesdevice (rid, update_time, id);
        CREATE INDEX IF NOT EXISTS idx_token_rid_uuid ON api_rustdesktoken (rid, uuid);
        CREATE INDEX IF NOT EXISTS idx_user_oauth_user_op ON api_useroauth (user_id, op);",
    )
    .map_err(|e| format!("ensure v2 tables: {}", e))?;
    Ok(())
}

/// 控制台会话表：Rust 版自有，替代原 Python 版的 django_session（表名避开 django_ 前缀）。
/// 数据库缓存表：与 Django DatabaseCache 的 rustdesk_cache 同结构同数据格式（见 cache.rs）。
pub(crate) fn ensure_cache_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rustdesk_cache (
            cache_key varchar(255) NOT NULL PRIMARY KEY,
            value text NOT NULL,
            expires datetime NOT NULL
        );
        CREATE INDEX IF NOT EXISTS rustdesk_cache_expires ON rustdesk_cache (expires);",
    )
    .map_err(|e| format!("ensure cache table: {}", e))
}

pub(crate) fn ensure_session_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rustdesk_session (
            session_key TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            csrf_token TEXT NOT NULL,
            data TEXT NOT NULL DEFAULT '{}',
            expire_date TEXT NOT NULL,
            auth_hash TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS rustdesk_session_expire ON rustdesk_session (expire_date);",
    )
    .map_err(|e| format!("ensure v2 tables: {}", e))?;
    // 旧库的 rustdesk_session 没有 auth_hash 列：补上（旧会话因指纹为空会要求重新登录）。
    let has_auth_hash = conn
        .prepare("PRAGMA table_info(rustdesk_session)")
        .and_then(|mut stmt| {
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            Ok(rows.filter_map(|r| r.ok()).any(|n| n == "auth_hash"))
        })
        .unwrap_or(true);
    if !has_auth_hash {
        conn.execute_batch(
            "ALTER TABLE rustdesk_session ADD COLUMN auth_hash TEXT NOT NULL DEFAULT '';",
        )
        .map_err(|e| format!("ensure v2 tables: {}", e))?;
    }
    Ok(())
}
