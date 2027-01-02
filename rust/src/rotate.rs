//! `rustdesk-api rotate-secrets [--dry-run]`：把数据库中的敏感字段重新加密为当前密钥下的 v2 密文。
//! 对应 Python 版 `manage.py rotate_secrets`；任一字段解密失败时整批不写入。

use rusqlite::{params, Connection};

use crate::{config::Config, crypto::SecretStore, db};

/// 需要轮换的敏感字段：表、列、额外过滤条件。
const TARGETS: &[(&str, &str, Option<&str>)] = &[
    ("api_addressbookpeer", "password", None),
    ("api_oauthprovider", "client_secret", None),
    ("api_oidclogin", "access_token", None),
    (
        "api_systemsetting",
        "value",
        Some("key = 'oidc_client_secret'"),
    ),
];

fn rotate_all(conn: &Connection, secrets: &SecretStore, dry_run: bool) -> Result<usize, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("事务开启失败：{}", e))?;
    let mut changed = 0usize;
    for (table, column, filter) in TARGETS {
        let where_clause = match filter {
            Some(f) => format!(" WHERE {} AND {} <> ''", f, column),
            None => format!(" WHERE {} <> ''", column),
        };
        let sql = format!(
            "SELECT id, {c} FROM {t}{w} ORDER BY id",
            c = column,
            t = table,
            w = where_clause
        );
        let mut stmt = tx
            .prepare(&sql)
            .map_err(|e| format!("读取 {} 失败：{}", table, e))?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| format!("读取 {} 失败：{}", table, e))?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);
        for (id, value) in rows {
            if !secrets.needs_rotation(&value) {
                continue;
            }
            let rotated = secrets.rotate(&value)?;
            changed += 1;
            if dry_run {
                continue;
            }
            let update = format!("UPDATE {} SET {} = ?1 WHERE id = ?2", table, column);
            tx.execute(&update, params![rotated, id])
                .map_err(|e| format!("写入 {} 失败：{}", table, e))?;
            if *table == "api_systemsetting" {
                let key: Option<String> = tx
                    .query_row(
                        "SELECT key FROM api_systemsetting WHERE id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(k) = key {
                    let cache_key = format!("syssetting:{}", k);
                    let _ = tx.execute(
                        "DELETE FROM rustdesk_cache WHERE cache_key = ?1",
                        params![cache_key],
                    );
                }
            }
        }
    }
    if dry_run {
        tx.rollback().ok();
    } else {
        tx.commit().map_err(|e| format!("提交失败：{}", e))?;
    }
    Ok(changed)
}

/// 子命令入口：`rustdesk-api rotate-secrets [--dry-run]`。
pub fn cli(args: &[String]) -> i32 {
    let mut dry_run = false;
    for a in args {
        match a.as_str() {
            "--dry-run" => dry_run = true,
            other => {
                eprintln!("rotate-secrets: 未知参数 {}", other);
                return 2;
            }
        }
    }
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let pool = match db::init_pool(&cfg.db_path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let secrets = SecretStore::new(
        &cfg.secret_key,
        &cfg.secret_encryption_key,
        &cfg.secret_encryption_old_keys,
    );
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("无法连接数据库：{}", e);
            return 1;
        }
    };
    match rotate_all(&conn, &secrets, dry_run) {
        Ok(n) => {
            if dry_run {
                println!("需要轮换的字段数：{}（dry-run，未写入）", n);
            } else {
                println!("已轮换的字段数：{}", n);
            }
            0
        }
        Err(e) => {
            eprintln!("敏感字段轮换失败（未写入任何改动）：{}", e);
            1
        }
    }
}
