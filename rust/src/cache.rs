//! 缓存层：进程内缓存 / 与 Django DatabaseCache 兼容的数据库缓存。
//!
//! 原 Python 版默认使用 DatabaseCache（表 rustdesk_cache）：键为 `:1:<key>`，值是
//! base64(pickle.dumps(value))，expires 是朴素的 UTC 时间。这里按同样的格式读写这张表，
//! 两种实现就可以共用同一份限流计数与设置缓存，切换后端不会丢失计数窗口。

use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Number, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const KEY_PREFIX: &str = ":1:";
/// Django 缓存默认 TIMEOUT=300：incr 内部走 set()，会把过期时间重置为默认 300 秒。
const DEFAULT_TIMEOUT_SECS: i64 = 300;
const MAX_ENTRIES: i64 = 5000;
const CULL_FREQUENCY: i64 = 3;
/// db_set 每次写都 COUNT(*) 扫一遍缓存表太贵；每 N 次写才检查一次容量（过期清理仍按需触发）。
const CULL_CHECK_EVERY: u64 = 32;

pub struct MemEntry {
    value: Value,
    expires: Instant,
}

pub enum Cache {
    Memory(Mutex<HashMap<String, MemEntry>>),
    Db {
        conn: Mutex<Connection>,
        writes: AtomicU64,
    },
}

impl Cache {
    /// 对齐 settings.py 的缓存选择：CACHE_BACKEND 为 locmem/local/memory 用进程内缓存，
    /// 其余（默认 db）用 rustdesk_cache 表。
    pub fn new(backend: &str, db_path: &Path) -> Result<Cache, String> {
        if backend == "locmem" {
            return Ok(Cache::Memory(Mutex::new(HashMap::new())));
        }
        let conn = Connection::open(db_path).map_err(|e| format!("open cache db: {}", e))?;
        conn.busy_timeout(Duration::from_secs(20))
            .map_err(|e| format!("cache db busy_timeout: {}", e))?;
        // 与连接池一致的日志模式：默认的 journal_mode=DELETE + synchronous=FULL 会让每次
        // 缓存写都 fsync 一次（健康检查每请求写一次缓存，实测吞吐从 ~2000rps 掉到 ~40rps）。
        let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
        crate::db::ensure_cache_table(&conn)?;
        Ok(Cache::Db {
            conn: Mutex::new(conn),
            writes: AtomicU64::new(0),
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Cache::Memory(_) => "locmem",
            Cache::Db { .. } => "db",
        }
    }

    /// 读缓存：区分「没有这个键 / 已过期」（Ok(None)）与「后端读失败」（Err）。
    /// 限流等安全相关调用必须用这个版本，读失败时按 Python 版 throttle 的做法 fail-closed。
    pub fn get_checked(&self, key: &str) -> Result<Option<Value>, String> {
        match self {
            Cache::Memory(map) => {
                let guard = map.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = guard.get(key) else {
                    return Ok(None);
                };
                if entry.expires <= Instant::now() {
                    return Ok(None);
                }
                Ok(Some(entry.value.clone()))
            }
            Cache::Db { conn, .. } => {
                let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                let db_key = db_key(key);
                let row: Option<(String, String)> = guard
                    .query_row(
                        "SELECT value, expires FROM rustdesk_cache WHERE cache_key = ?1",
                        params![db_key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| format!("cache read: {}", e))?;
                let Some((value, expires)) = row else {
                    return Ok(None);
                };
                if is_expired(&expires) {
                    let _ = guard.execute(
                        "DELETE FROM rustdesk_cache WHERE cache_key = ?1",
                        params![db_key],
                    );
                    return Ok(None);
                }
                decode_value(&value)
                    .map(Some)
                    .ok_or_else(|| "cache value decode failed".to_string())
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.get_checked(key).ok().flatten()
    }

    pub fn set(&self, key: &str, value: &Value, ttl_secs: i64) {
        let ttl = ttl_secs.max(1);
        match self {
            Cache::Memory(map) => {
                let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
                mem_put(
                    &mut guard,
                    key,
                    value.clone(),
                    Instant::now() + Duration::from_secs(ttl as u64),
                );
            }
            Cache::Db { conn, writes } => {
                let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                let n = writes.fetch_add(1, Ordering::Relaxed);
                db_set(&mut guard, key, value, ttl, n % CULL_CHECK_EVERY == 0);
            }
        }
    }

    /// 只在键不存在或已过期时写入（Django cache.add）。
    pub fn add(&self, key: &str, value: &Value, ttl_secs: i64) -> bool {
        let ttl = ttl_secs.max(1);
        match self {
            Cache::Memory(map) => {
                let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                match guard.get(key) {
                    Some(e) if e.expires > now => false,
                    _ => {
                        mem_put(
                            &mut guard,
                            key,
                            value.clone(),
                            now + Duration::from_secs(ttl as u64),
                        );
                        true
                    }
                }
            }
            Cache::Db { conn, writes } => {
                let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                let n = writes.fetch_add(1, Ordering::Relaxed);
                db_add(&mut guard, key, value, ttl, n % CULL_CHECK_EVERY == 0)
            }
        }
    }

    /// 对应 throttle._increment：键不存在/已过期时按 1 起算并带上 ttl；
    /// 已存在时 +1 并把过期时间重置为缓存默认的 300 秒（Django incr 走 set()）。
    fn incr_impl(&self, key: &str, ttl_secs: i64) -> i64 {
        let ttl = ttl_secs.max(1);
        match self {
            Cache::Memory(map) => {
                let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                match guard.get_mut(key) {
                    Some(e) if e.expires > now => {
                        let next = e.value.as_i64().map(|n| n.saturating_add(1));
                        match next {
                            Some(n) => {
                                e.value = Value::from(n);
                                e.expires = now + Duration::from_secs(DEFAULT_TIMEOUT_SECS as u64);
                                n
                            }
                            None => 0,
                        }
                    }
                    _ => {
                        mem_put(
                            &mut guard,
                            key,
                            Value::from(1),
                            now + Duration::from_secs(ttl as u64),
                        );
                        1
                    }
                }
            }
            Cache::Db { conn, .. } => {
                let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                db_incr(&mut guard, key, ttl)
            }
        }
    }

    pub fn incr(&self, key: &str, ttl_secs: i64) -> i64 {
        self.incr_impl(key, ttl_secs)
    }

    pub fn add_then_incr(&self, key: &str, ttl_secs: i64) -> i64 {
        self.incr_impl(key, ttl_secs)
    }

    pub fn delete(&self, key: &str) {
        match self {
            Cache::Memory(map) => {
                map.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
            }
            Cache::Db { conn, .. } => {
                let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                let _ = guard.execute(
                    "DELETE FROM rustdesk_cache WHERE cache_key = ?1",
                    params![db_key(key)],
                );
            }
        }
    }
}

/// 进程内缓存写入：超过 MAX_ENTRIES 时先清过期项，仍超限则按过期时间淘汰最早的条目。
/// 没有这一步，高基数限流键（随机 IP/用户名）会让 locmem 模式内存无限增长。
fn mem_put(map: &mut HashMap<String, MemEntry>, key: &str, value: Value, expires: Instant) {
    map.insert(key.to_string(), MemEntry { value, expires });
    if map.len() <= MAX_ENTRIES as usize {
        return;
    }
    let now = Instant::now();
    map.retain(|_, e| e.expires > now);
    if map.len() > MAX_ENTRIES as usize {
        let mut keys: Vec<(String, Instant)> =
            map.iter().map(|(k, e)| (k.clone(), e.expires)).collect();
        keys.sort_by_key(|(_, exp)| *exp);
        let drop_n = keys.len() - MAX_ENTRIES as usize;
        for (k, _) in keys.into_iter().take(drop_n) {
            map.remove(&k);
        }
    }
}

fn db_key(key: &str) -> String {
    format!("{}{}", KEY_PREFIX, key)
}

// Django 设置 USE_TZ=False：DatabaseCache 里的 expires 是本地（Asia/Shanghai）朴素时间，
// 与 timezone.now() 比较。这里必须同样用本地时间，否则与 Python 互读会差 8 小时。
fn now_text() -> String {
    crate::util::fmt_dt_seconds(&crate::util::now())
}

fn now_plus(secs: i64) -> String {
    crate::util::fmt_dt_seconds(&(crate::util::now() + time::Duration::seconds(secs)))
}

fn is_expired(expires: &str) -> bool {
    match crate::util::parse_dt(expires) {
        Some(dt) => dt <= crate::util::now(),
        None => true,
    }
}

fn db_set(
    conn: &mut Connection,
    key: &str,
    value: &Value,
    ttl_secs: i64,
    check_cull: bool,
) -> bool {
    let key_db = db_key(key);
    let expires = now_plus(ttl_secs);
    let encoded = encode_value(value);
    // 对齐 DatabaseCache._base_set：条目数超过 MAX_ENTRIES 时先清理过期行，必要时按 1/3 裁剪。
    // 容量检查改为每 CULL_CHECK_EVERY 次写做一次，避免每次 set 都全表 COUNT(*)。
    if check_cull {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM rustdesk_cache", [], |r| r.get(0))
            .unwrap_or(0);
        if count > MAX_ENTRIES {
            cull(conn);
        }
    }
    // 单条 UPSERT：等价于「存在则 UPDATE、不存在则 INSERT」，少一次 SELECT 与一次提交。
    conn.execute(
        "INSERT INTO rustdesk_cache (cache_key, value, expires) VALUES (?1, ?2, ?3) \
         ON CONFLICT(cache_key) DO UPDATE SET value = excluded.value, expires = excluded.expires",
        params![key_db, encoded, expires],
    )
    .is_ok()
}

fn db_add(
    conn: &mut Connection,
    key: &str,
    value: &Value,
    ttl_secs: i64,
    check_cull: bool,
) -> bool {
    let key_db = db_key(key);
    let existing: Option<String> = conn
        .query_row(
            "SELECT expires FROM rustdesk_cache WHERE cache_key = ?1",
            params![key_db],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if let Some(exp) = existing {
        if !is_expired(&exp) {
            return false;
        }
    }
    db_set(conn, key, value, ttl_secs, check_cull)
}

fn db_incr(conn: &mut Connection, key: &str, ttl_secs: i64) -> i64 {
    let key_db = db_key(key);
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return 0;
    };
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT value, expires FROM rustdesk_cache WHERE cache_key = ?1",
            params![key_db],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let (out, changed) = match row {
        Some((value, expires)) if !is_expired(&expires) => {
            match decode_value(&value).and_then(|v| v.as_i64()) {
                Some(n) => {
                    let next = n.saturating_add(1);
                    let expires = now_plus(DEFAULT_TIMEOUT_SECS);
                    let ok = tx
                        .execute(
                            "UPDATE rustdesk_cache SET value = ?1, expires = ?2 WHERE cache_key = ?3",
                            params![encode_value(&Value::from(next)), expires, key_db],
                        )
                        .is_ok();
                    (if ok { next } else { 0 }, true)
                }
                None => (0, false),
            }
        }
        _ => {
            let expires = now_plus(ttl_secs);
            let ok = tx
                .execute(
                    "INSERT INTO rustdesk_cache (cache_key, value, expires) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(cache_key) DO UPDATE SET value = excluded.value, expires = excluded.expires",
                    params![key_db, encode_value(&Value::from(1)), expires],
                )
                .is_ok();
            (if ok { 1 } else { 0 }, true)
        }
    };
    if changed {
        let _ = tx.commit();
    }
    out
}

fn cull(conn: &Connection) {
    let now = now_text();
    let _ = conn.execute(
        "DELETE FROM rustdesk_cache WHERE expires < ?1",
        params![now],
    );
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM rustdesk_cache", [], |r| r.get(0))
        .unwrap_or(0);
    if remaining > MAX_ENTRIES {
        let cull_num = remaining / CULL_FREQUENCY;
        let last: Option<String> = conn
            .query_row(
                "SELECT cache_key FROM rustdesk_cache ORDER BY cache_key ASC LIMIT 1 OFFSET ?1",
                params![cull_num],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(k) = last {
            let _ = conn.execute(
                "DELETE FROM rustdesk_cache WHERE cache_key < ?1",
                params![k],
            );
        }
    }
}

pub fn encode_value(value: &Value) -> String {
    let mut out: Vec<u8> = vec![0x80, 0x02]; // PROTO 2：Python 3 的 pickle.loads 都能读
    encode_pickle_value(value, &mut out);
    out.push(b'.');
    base64::engine::general_purpose::STANDARD.encode(out)
}

fn encode_pickle_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(b'N'),
        Value::Bool(true) => out.push(0x88),
        Value::Bool(false) => out.push(0x89),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                long1(i as i128, out);
            } else if let Some(u) = n.as_u64() {
                long1(u as i128, out);
            } else {
                out.push(b'G');
                out.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_be_bytes());
            }
        }
        Value::String(s) => {
            let bytes = s.as_bytes();
            out.push(b'X');
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Value::Array(items) => {
            out.push(b']');
            for item in items {
                encode_pickle_value(item, out);
                out.push(b'a');
            }
        }
        Value::Object(map) => {
            out.push(b'}');
            for (k, val) in map {
                encode_pickle_value(&Value::String(k.clone()), out);
                encode_pickle_value(val, out);
                out.push(b's');
            }
        }
    }
}

/// LONG1：两字节补码的小端字节串，长度不超过 255 字节。
fn long1(value: i128, out: &mut Vec<u8>) {
    let mut bytes = value.to_le_bytes().to_vec();
    while bytes.len() > 1 {
        let last = bytes[bytes.len() - 1];
        let second_last = bytes[bytes.len() - 2];
        let sign_dup =
            (last == 0x00 && second_last & 0x80 == 0) || (last == 0xff && second_last & 0x80 != 0);
        if !sign_dup {
            break;
        }
        bytes.pop();
    }
    out.push(0x8a);
    out.push(bytes.len() as u8);
    out.extend_from_slice(&bytes);
}

pub fn decode_value(encoded: &str) -> Option<Value> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    pickle_decode(&raw)
}

fn pickle_int(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        return Number::from(0).into();
    }
    let mut acc: i128 = 0;
    for (i, b) in bytes.iter().enumerate() {
        acc |= (*b as i128) << (8 * i);
    }
    let bits = 8 * bytes.len() as u32;
    if bits > 0 && bits < 128 && (bytes[bytes.len() - 1] & 0x80 != 0) {
        acc -= 1i128 << bits;
    }
    if let Ok(i) = i64::try_from(acc) {
        Number::from(i)
    } else if let Ok(u) = u64::try_from(acc) {
        Number::from(u)
    } else {
        Number::from_f64(acc as f64).unwrap_or_else(|| Number::from(0))
    }
    .into()
}

/// 简易 pickle 读取器：只覆盖 Django 缓存里会出现的 JSON 兼容值（None/bool/int/float/str/list/dict）。
/// 读不出来的值按缓存未命中处理，而不是报错。
enum PickleItem {
    Val(Value),
    Mark,
}

fn pop_until_mark(stack: &mut Vec<PickleItem>) -> Option<Vec<Value>> {
    let mut items = Vec::new();
    loop {
        match stack.pop()? {
            PickleItem::Mark => break,
            PickleItem::Val(v) => items.push(v),
        }
    }
    items.reverse();
    Some(items)
}

fn tuple_n(stack: &mut Vec<PickleItem>, n: usize) -> Option<()> {
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        match stack.pop()? {
            PickleItem::Val(v) => items.push(v),
            PickleItem::Mark => return None,
        }
    }
    items.reverse();
    stack.push(PickleItem::Val(Value::Array(items)));
    Some(())
}

fn pickle_decode(bytes: &[u8]) -> Option<Value> {
    let mut stack: Vec<PickleItem> = Vec::new();
    let mut memo: Vec<Value> = Vec::new();
    let mut pos: usize = 0;
    let mut result: Option<Value> = None;
    let top = |stack: &[PickleItem]| -> Option<Value> {
        match stack.last() {
            Some(PickleItem::Val(v)) => Some(v.clone()),
            _ => None,
        }
    };
    let push = |stack: &mut Vec<PickleItem>, v: Value| stack.push(PickleItem::Val(v));
    while pos < bytes.len() {
        let op = bytes[pos];
        pos += 1;
        match op {
            0x80 => pos += 1, // PROTO
            0x95 => pos += 8, // FRAME
            0x2e => {
                // STOP
                result = stack.pop().and_then(|it| match it {
                    PickleItem::Val(v) => Some(v),
                    PickleItem::Mark => None,
                });
                break;
            }
            0x4e => push(&mut stack, Value::Null), // NONE
            0x88 => push(&mut stack, Value::Bool(true)), // NEWTRUE
            0x89 => push(&mut stack, Value::Bool(false)),
            0x4b => {
                // BININT1
                let b = *bytes.get(pos)?;
                pos += 1;
                push(&mut stack, Value::from(b));
            }
            0x4d => {
                // BININT2
                let lo = *bytes.get(pos)? as u16;
                let hi = *bytes.get(pos + 1)? as u16;
                pos += 2;
                push(&mut stack, Value::from(lo | (hi << 8)));
            }
            0x4a => {
                // BININT（4 字节有符号）
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                push(&mut stack, Value::from(i32::from_le_bytes(a) as i64));
            }
            0x8a => {
                // LONG1
                let n = *bytes.get(pos)? as usize;
                pos += 1;
                let body = bytes.get(pos..pos + n)?;
                pos += n;
                push(&mut stack, pickle_int(body));
            }
            0x8b => {
                // LONG4
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                let n = u32::from_le_bytes(a) as usize;
                let body = bytes.get(pos..pos + n)?;
                pos += n;
                push(&mut stack, pickle_int(body));
            }
            0x47 => {
                // BINFLOAT（大端，8 字节）
                let mut a = [0u8; 8];
                a.copy_from_slice(bytes.get(pos..pos + 8)?);
                pos += 8;
                let f = f64::from_be_bytes(a);
                push(
                    &mut stack,
                    Number::from_f64(f)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                );
            }
            0x8c => {
                // SHORT_BINUNICODE
                let n = *bytes.get(pos)? as usize;
                pos += 1;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(
                    &mut stack,
                    Value::String(String::from_utf8_lossy(s).into_owned()),
                );
            }
            0x58 => {
                // BINUNICODE
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                let n = u32::from_le_bytes(a) as usize;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(
                    &mut stack,
                    Value::String(String::from_utf8_lossy(s).into_owned()),
                );
            }
            0x8d => {
                // BINUNICODE8
                let mut a = [0u8; 8];
                a.copy_from_slice(bytes.get(pos..pos + 8)?);
                pos += 8;
                let n = u64::from_le_bytes(a) as usize;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(
                    &mut stack,
                    Value::String(String::from_utf8_lossy(s).into_owned()),
                );
            }
            0x55 => {
                // SHORT_BINSTRING（py2 str → 按 latin1 处理）
                let n = *bytes.get(pos)? as usize;
                pos += 1;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(&mut stack, Value::String(latin1(s)));
            }
            0x54 => {
                // BINSTRING
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                let n = u32::from_le_bytes(a) as usize;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(&mut stack, Value::String(latin1(s)));
            }
            0x43 => {
                // SHORT_BINBYTES
                let n = *bytes.get(pos)? as usize;
                pos += 1;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(
                    &mut stack,
                    Value::String(String::from_utf8_lossy(s).into_owned()),
                );
            }
            0x42 => {
                // BINBYTES
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                let n = u32::from_le_bytes(a) as usize;
                let s = bytes.get(pos..pos + n)?;
                pos += n;
                push(
                    &mut stack,
                    Value::String(String::from_utf8_lossy(s).into_owned()),
                );
            }
            0x5d => push(&mut stack, Value::Array(Vec::new())), // EMPTY_LIST
            0x7d => push(&mut stack, Value::Object(Default::default())), // EMPTY_DICT
            0x8f => push(&mut stack, Value::Array(Vec::new())), // EMPTY_SET
            0x28 => stack.push(PickleItem::Mark),               // MARK
            0x61 => {
                // APPEND
                let v = stack.pop().and_then(|it| match it {
                    PickleItem::Val(v) => Some(v),
                    PickleItem::Mark => None,
                })?;
                let mut list = top(&stack)?;
                list.as_array_mut()?.push(v);
                stack.pop();
                push(&mut stack, list);
            }
            0x65 => {
                // APPENDS
                let items = pop_until_mark(&mut stack)?;
                let mut list = top(&stack)?;
                list.as_array_mut()?.extend(items);
                stack.pop();
                push(&mut stack, list);
            }
            0x73 => {
                // SETITEM
                let v = stack.pop().and_then(|it| match it {
                    PickleItem::Val(v) => Some(v),
                    PickleItem::Mark => None,
                })?;
                let k = stack.pop().and_then(|it| match it {
                    PickleItem::Val(v) => Some(v),
                    PickleItem::Mark => None,
                })?;
                let mut dict = top(&stack)?;
                let key = k.as_str()?.to_string();
                dict.as_object_mut()?.insert(key, v);
                stack.pop();
                push(&mut stack, dict);
            }
            0x75 => {
                // SETITEMS：MARK 之后是 k1,v1,k2,v2...
                let items = pop_until_mark(&mut stack)?;
                let mut dict = top(&stack)?;
                let obj = dict.as_object_mut()?;
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    obj.insert(k.as_str()?.to_string(), v);
                }
                stack.pop();
                push(&mut stack, dict);
            }
            0x74 => {
                // TUPLE
                let items = pop_until_mark(&mut stack)?;
                push(&mut stack, Value::Array(items));
            }
            0x85 => tuple_n(&mut stack, 1)?, // TUPLE1
            0x86 => tuple_n(&mut stack, 2)?, // TUPLE2
            0x87 => tuple_n(&mut stack, 3)?, // TUPLE3
            0x94 => {
                // MEMOIZE
                memo.push(top(&stack)?);
            }
            0x71 => {
                // BINPUT
                let idx = *bytes.get(pos)? as usize;
                pos += 1;
                memo_set(&mut memo, idx, top(&stack)?);
            }
            0x72 => {
                // LONG_BINPUT
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                memo_set(&mut memo, u32::from_le_bytes(a) as usize, top(&stack)?);
            }
            0x68 => {
                // BINGET
                let idx = *bytes.get(pos)? as usize;
                pos += 1;
                push(&mut stack, memo.get(idx)?.clone());
            }
            0x6a => {
                // LONG_BINGET
                let mut a = [0u8; 4];
                a.copy_from_slice(bytes.get(pos..pos + 4)?);
                pos += 4;
                let idx = u32::from_le_bytes(a) as usize;
                push(&mut stack, memo.get(idx)?.clone());
            }
            0x30 => {
                stack.pop(); // POP
            }
            0x31 => {
                pop_until_mark(&mut stack)?; // POP_MARK
            }
            _ => return None,
        }
    }
    result
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

fn memo_set(memo: &mut Vec<Value>, idx: usize, value: Value) {
    if idx >= memo.len() {
        memo.resize(idx + 1, Value::Null);
    }
    memo[idx] = value;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_python_protocol5_values() {
        assert_eq!(
            decode_value("gAWVBQAAAAAAAACMATGULg=="),
            Some(Value::String("1".into()))
        );
        assert_eq!(decode_value("gAVLAS4="), Some(Value::from(1)));
        assert_eq!(decode_value("gAVOLg=="), Some(Value::Null));
        assert_eq!(decode_value("gAWILg=="), Some(Value::Bool(true)));
        assert_eq!(
            decode_value("gAWVCwAAAAAAAABdlChLAUsCSwNlLg=="),
            Some(serde_json::json!([1, 2, 3]))
        );
        assert_eq!(
            decode_value("gAWVIwAAAAAAAAB9lCiMA3RhZ5SMAnYxlIwDdXJslIwAlIwFZXJyb3KUaAR1Lg=="),
            Some(serde_json::json!({"tag": "v1", "url": "", "error": ""}))
        );
        assert_eq!(
            decode_value("gAWVCAAAAAAAAACKBezlZkHjLg=="),
            Some(Value::from(-123456789012i64))
        );
        assert_eq!(
            decode_value("gAWVCgAAAAAAAABHP/gAAAAAAAAu"),
            Some(serde_json::json!(1.5))
        );
        assert_eq!(decode_value("gAVdlC4="), Some(serde_json::json!([])));
        assert_eq!(decode_value("gAV9lC4="), Some(serde_json::json!({})));
    }

    #[test]
    fn encode_values_round_trip() {
        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::from(1),
            Value::from(i64::MAX / 2),
            Value::from(-123456789012i64),
            serde_json::json!(1.5),
            Value::String("1".into()),
            Value::String("中文".into()),
            serde_json::json!([1, 2, 3]),
            serde_json::json!({"tag": "v1", "url": "", "error": ""}),
            serde_json::json!({"nested": {"list": [true, null, "x"]}}),
        ];
        for v in values {
            let encoded = encode_value(&v);
            assert_eq!(decode_value(&encoded), Some(v));
        }
    }

    #[test]
    fn memory_cache_counts_and_ttl() {
        let cache = Cache::Memory(Mutex::new(HashMap::new()));
        assert_eq!(cache.get("k"), None);
        assert_eq!(cache.add_then_incr("k", 300), 1);
        assert_eq!(cache.add_then_incr("k", 300), 2);
        assert_eq!(cache.get("k"), Some(Value::from(2)));
        assert!(!cache.add("k", &Value::from(9), 5));
        cache.set("k", &Value::String("x".into()), 5);
        assert_eq!(cache.get("k"), Some(Value::String("x".into())));
        cache.delete("k");
        assert_eq!(cache.get("k"), None);
        assert_eq!(cache.incr("n", 60), 1);
        assert_eq!(cache.incr("n", 60), 2);
    }
}
