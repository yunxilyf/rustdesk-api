//! 应用状态：配置、连接池、缓存（对应 原 Python 版 cache 的限流/设置缓存）。

use crate::cache::Cache;
use crate::config::Config;
use crate::crypto::SecretStore;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use serde_json::Value;

pub struct AppState {
    pub cfg: Config,
    pub pool: Pool<SqliteConnectionManager>,
    pub secrets: SecretStore,
    /// 默认是 rustdesk_cache 表（与 Python 版 Django DatabaseCache 共用）；
    /// CACHE_BACKEND=locmem 时为进程内缓存。
    pub cache: Cache,
    pub http: reqwest::Client,
}

impl AppState {
    pub fn cache_get_text(&self, key: &str) -> Option<String> {
        self.cache
            .get(key)
            .and_then(|v| v.as_str().map(|s| s.to_string()))
    }

    pub fn cache_set_text(&self, key: &str, value: &str, ttl_secs: i64) {
        self.cache
            .set(key, &Value::String(value.to_string()), ttl_secs);
    }

    pub fn cache_get_int(&self, key: &str) -> i64 {
        self.cache_get_int_checked(key).unwrap_or(0)
    }

    /// 与 cache_get_int 相同，但把缓存后端的读取失败暴露给调用方（限流要 fail-closed）。
    pub fn cache_get_int_checked(&self, key: &str) -> Result<i64, String> {
        Ok(self
            .cache
            .get_checked(key)?
            .and_then(|v| v.as_i64())
            .unwrap_or(0))
    }

    /// 读取 JSON 值（Python 版缓存的 dict/list）：数据库里是 pickle，进程内是 Value。
    pub fn cache_get_json(&self, key: &str) -> Option<Value> {
        self.cache.get(key)
    }

    pub fn cache_set_json(&self, key: &str, value: &Value, ttl_secs: i64) {
        self.cache.set(key, value, ttl_secs);
    }

    pub fn cache_backend(&self) -> &'static str {
        self.cache.name()
    }

    /// 对应 throttle._increment：键不存在/已过期时按 1 起算并带上 ttl；
    /// 已存在时 +1 并把过期时间重置为缓存默认的 300 秒（Django incr 走 set()）。
    pub fn cache_incr(&self, key: &str, ttl_secs: i64) -> i64 {
        self.cache.incr(key, ttl_secs)
    }

    pub fn cache_add_then_incr(&self, key: &str, ttl_secs: i64) -> i64 {
        self.cache.add_then_incr(key, ttl_secs)
    }

    pub fn cache_delete(&self, key: &str) {
        self.cache.delete(key);
    }
}
