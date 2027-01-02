//! 请求上下文与 Python 风格取值工具。

use crate::state::AppState;
use crate::throttle;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

pub struct Ctx {
    pub method: Method,
    pub headers: HeaderMap,
    pub query: HashMap<String, String>,
    pub body: Bytes,
    pub ip: String,
    pub host: String,
    pub scheme: String,
}

impl Ctx {
    pub fn new(
        state: Arc<AppState>,
        method: Method,
        headers: HeaderMap,
        query: HashMap<String, String>,
        body: Bytes,
        addr: Option<SocketAddr>,
    ) -> Ctx {
        let remote = addr.map(|a| a.ip());
        let ip = throttle::client_ip(&state, &headers, remote);
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "localhost".to_string());
        let forwarded_https = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("https")
            })
            .unwrap_or(false);
        // 与 security::is_secure_request 同一规则：直连对端不在可信代理网段时，转发头不可信。
        let trusted_peer = remote
            .map(|ip| {
                state
                    .cfg
                    .trusted_proxy_cidrs
                    .iter()
                    .any(|c| throttle::cidr_match(c, &ip))
            })
            .unwrap_or(false);
        // 对齐 Django 的 request.scheme / is_secure()：只有经信任代理转发的 X-Forwarded-Proto: https
        // 才算安全请求（gunicorn 生产版同样按该头设置 wsgi.url_scheme）。HTTPS=1 只是部署开关，
        // 负责安全 Cookie、HSTS 与 SSL 跳转的默认值，不等于每条请求都是 https。
        let scheme = if (state.cfg.behind_proxy || state.cfg.internal_proxy)
            && trusted_peer
            && forwarded_https
        {
            "https"
        } else {
            "http"
        };
        Ctx {
            method,
            headers,
            query,
            body,
            ip,
            host,
            scheme: scheme.to_string(),
        }
    }

    pub fn is_https(&self) -> bool {
        self.scheme == "https"
    }

    /// request.build_absolute_uri("/")
    pub fn absolute_root(&self) -> String {
        format!("{}://{}/", self.scheme, self.host)
    }

    /// 解析请求体为 JSON；空/非法返回 None。
    pub fn json_any(&self) -> Option<Value> {
        // Python 侧是 json.loads(request.body.decode())：非 UTF-8 直接判为无效 JSON。
        let text = std::str::from_utf8(&self.body).ok()?.trim();
        if text.is_empty() {
            return None;
        }
        serde_json::from_str::<Value>(text).ok()
    }

    /// _body：解析成对象，失败返回空对象。
    pub fn dict_body(&self) -> Value {
        match self.json_any() {
            Some(v) if v.is_object() => v,
            _ => Value::Object(Map::new()),
        }
    }

    pub fn q(&self, key: &str) -> String {
        self.query.get(key).cloned().unwrap_or_default()
    }

    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }
}

/// Python str() 对 JSON 值的近似。
pub fn pystr(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => py_repr(other),
    }
}

/// Python 真值判定（None/false/0/""/空容器为假）。
fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python repr() 对字符串的近似：默认单引号，转义反斜杠与引号、换行、制表符。
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python repr() 对 JSON 值的近似（str(list) / str(dict) 走这条）。
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => py_str_repr(s),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(py_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(o) => {
            let items: Vec<String> = o
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// data.get(key, "") 后 str()：缺失 → 默认值；null → "None"。
pub fn get_s(obj: &Value, key: &str) -> String {
    match obj.get(key) {
        Some(v) => pystr(Some(v)),
        None => String::new(),
    }
}

/// (data.get(key) or "")：缺失/null/空串/false → ""。
pub fn get_or_empty(obj: &Value, key: &str) -> String {
    match obj.get(key) {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(v) if json_truthy(v) => py_repr(v),
        Some(_) => String::new(),
    }
}

/// Python 的 max(1, int(x)) 风格分页参数。
pub fn page_params(
    query: &HashMap<String, String>,
    default_size: i64,
    max_size: i64,
) -> (i64, i64) {
    let parse = |name: &str, default: i64| -> i64 {
        match query.get(name) {
            Some(raw) => py_int(raw)
                .map(|v| v.clamp(1, i64::MAX as i128) as i64)
                .unwrap_or(default),
            None => default,
        }
    };
    let page_size = parse("pageSize", default_size).min(max_size);
    let current = parse("current", 1);
    (current, page_size)
}

/// Python int(str) 的近似：允许首尾空白、正负号；下划线只能出现在两个数字之间
/// （"1_0" 合法，"1__0" / "_1" / "1_" 非法）。超出 i128 的纯数字按符号饱和。
pub(crate) fn py_int(raw: &str) -> Option<i128> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut cleaned = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
            if !(prev_digit && next_digit) {
                return None;
            }
            continue;
        }
        cleaned.push(c);
    }
    if let Ok(v) = cleaned.parse::<i128>() {
        return Some(v);
    }
    // 超长整数：Python 会算出来（后续切片得到空页或第一页），这里按符号饱和。
    let digits = cleaned.trim_start_matches(['+', '-']);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        return Some(if cleaned.starts_with('-') {
            i128::MIN
        } else {
            i128::MAX
        });
    }
    None
}

/// 解析查询串（percent-decode，'+' → 空格）。
pub fn parse_query(raw: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = pct_decode(k);
        let val = pct_decode(v);
        // 原 Python 版 QueryDict.get 取同名键的最后一个值。
        out.insert(key, val);
    }
    out
}

fn pct_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 从 axum Request 构造 Ctx（读取请求体、查询串、客户端地址）。
pub async fn into_ctx(state: &Arc<AppState>, req: axum::extract::Request) -> Ctx {
    let (parts, body) = req.into_parts();
    let addr = parts
        .extensions
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let bytes = axum::body::to_bytes(body, crate::security::MAX_REQUEST_BODY as usize)
        .await
        .unwrap_or_default();
    let query = parse_query(parts.uri.query().unwrap_or(""));
    Ctx::new(
        state.clone(),
        parts.method,
        parts.headers,
        query,
        bytes,
        addr,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qs(raw: &str) -> HashMap<String, String> {
        parse_query(raw)
    }

    #[test]
    fn page_params_follow_python_int_rules() {
        // Python int(): 下划线只能夹在两个数字之间。
        assert_eq!(page_params(&qs("current=1_0&pageSize=5"), 20, 200), (10, 5));
        assert_eq!(page_params(&qs("current=1__0"), 20, 200), (1, 20));
        assert_eq!(page_params(&qs("current=_1&pageSize=1_"), 20, 200), (1, 20));
        assert_eq!(page_params(&qs("current=%20+3%20"), 20, 200), (3, 20));
        assert_eq!(page_params(&qs("current=-5"), 20, 200), (1, 20));
        assert_eq!(
            page_params(&qs("current=abc&pageSize=999"), 20, 200),
            (1, 200)
        );
        // 超出 i128 的纯数字：Python 会算出超大页码 → 空页；这里饱和到 i64::MAX。
        assert_eq!(
            page_params(&qs(&format!("current={}", "9".repeat(60))), 20, 200),
            (i64::MAX, 20)
        );
    }

    #[test]
    fn pystr_and_get_or_empty_follow_python_repr() {
        let body = serde_json::json!({
            "zero": 0,
            "list": ["x", 1],
            "obj": {"a": 1},
            "empty": [],
            "text": "hi",
            "flag": true,
            "none": null
        });
        assert_eq!(get_or_empty(&body, "zero"), "");
        assert_eq!(get_or_empty(&body, "empty"), "");
        assert_eq!(get_or_empty(&body, "flag"), "True");
        assert_eq!(get_or_empty(&body, "text"), "hi");
        // Python: str(['x', 1]) == "['x', 1]"；str({'a': 1}) == "{'a': 1}"。
        assert_eq!(get_or_empty(&body, "list"), "['x', 1]");
        assert_eq!(get_or_empty(&body, "obj"), "{'a': 1}");
        assert_eq!(get_s(&body, "missing"), "");
        assert_eq!(get_s(&body, "none"), "None");
        assert_eq!(get_s(&body, "list"), "['x', 1]");
        assert_eq!(pystr(Some(&serde_json::json!("it's"))), "it's");
    }
}
