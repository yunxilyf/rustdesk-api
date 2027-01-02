//! 全局安全响应头、ALLOWED_HOSTS 校验与 HTTPS 重定向。
//!
//! 对应 Python 侧的 `api/security_headers.py`（SecurityHeadersMiddleware）、
//! 原 Python 版 `SecurityMiddleware`（HSTS / SECURE_SSL_REDIRECT）、
//! `XFrameOptionsMiddleware`（X-Frame-Options）与 `ALLOWED_HOSTS` 校验。

use crate::state::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::uri::PathAndQuery;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// 对齐 Django 的 DATA_UPLOAD_MAX_MEMORY_SIZE（settings.py：10MB）：请求体超过此大小直接 400。
pub const MAX_REQUEST_BODY: u64 = 10 * 1024 * 1024;

pub const CONSOLE_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'self'; form-action 'self'";
pub const WEB_CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data: https://fonts.gstatic.com; connect-src 'self'; worker-src 'self' blob:; object-src 'none'; base-uri 'self'; frame-ancestors 'self'; form-action 'self'";

/// 按 原 Python 版 `host_validation_re` 解析 Host：返回小写、去尾点的域名（IPv6 保留方括号）。
/// 非法格式（空主机、非数字端口、非法字符）返回 None，对应 原 Python 版 的 DisallowedHost。
fn parse_host(host_header: &str) -> Option<String> {
    let h = host_header.trim().to_ascii_lowercase();
    let (domain, port) = if let Some(rest) = h.strip_prefix('[') {
        let end = rest.find(']')?;
        let inside = &rest[..end];
        if inside.is_empty()
            || !inside
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return None;
        }
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            ""
        } else {
            after.strip_prefix(':')?
        };
        (format!("[{}]", inside), port)
    } else {
        let (d, p) = match h.split_once(':') {
            Some((d, p)) => (d, p),
            None => (h.as_str(), ""),
        };
        if d.is_empty()
            || !d
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return None;
        }
        (d.to_string(), p)
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(domain.trim_end_matches('.').to_string())
}

/// 原 Python 版 `ALLOWED_HOSTS` 语义：精确匹配、`*` 通配、`.example.com` 后缀匹配（与 is_same_domain 一致）。
pub fn host_allowed(patterns: &[String], host_header: &str) -> bool {
    let Some(host) = parse_host(host_header) else {
        return false;
    };
    for raw in patterns {
        let p = raw.to_ascii_lowercase();
        if p == "*" || p == host {
            return true;
        }
        if p.starts_with('.') && (host == p[1..] || host.ends_with(&p)) {
            return true;
        }
    }
    false
}

/// 原 Python 版 `SECURE_CROSS_ORIGIN_OPENER_POLICY`：DEBUG 关闭时所有响应带 same-origin。
const COOP: &str = "cross-origin-opener-policy";

fn base_headers(h: &mut HeaderMap, debug: bool) {
    h.entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    h.entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    if !debug {
        h.entry(header::HeaderName::from_static(COOP))
            .or_insert_with(|| HeaderValue::from_static("same-origin"));
    }
}

fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
        .unwrap_or(false)
}

/// 只有直连对端属于可信代理网段时才采信 X-Forwarded-Proto：后端端口若被绕过反向代理直连，
/// 客户端伪造该头就能让请求被判为 https（跳过 SSL 跳转、误发 HSTS）。CIDR 配置与 XFF 共用。
fn peer_is_trusted_proxy(trusted_cidrs: &[String], peer: Option<IpAddr>) -> bool {
    match peer {
        Some(ip) => trusted_cidrs
            .iter()
            .any(|c| crate::throttle::cidr_match(c, &ip)),
        None => false,
    }
}

pub fn is_secure_request(
    behind_proxy: bool,
    internal_proxy: bool,
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    trusted_cidrs: &[String],
) -> bool {
    (behind_proxy || internal_proxy)
        && peer_is_trusted_proxy(trusted_cidrs, peer)
        && forwarded_https(headers)
}

fn is_web_path(path: &str) -> bool {
    path == "/web" || path.starts_with("/web/")
}

/// 请求路径归一化（对齐 Python 前面的 HTTP/WSGI 服务器层，而不是 Django 本身）：
/// `http.server`/`waitress` 会把开头的多个斜杠折叠成一个，WSGI 会把 PATH_INFO 里的 `%2F` 解码成 `/`
/// 并因此在路由前切出新的路径段（`/api/health%2f` → `/api/health/`）。
pub fn normalize_path(path: &str) -> String {
    let folded = if path.starts_with("//") {
        format!("/{}", path.trim_start_matches('/'))
    } else {
        path.to_string()
    };
    folded.replace("%2F", "/").replace("%2f", "/")
}

/// 进入路由前重写请求 URI。必须用 tower 的 `MapRequestLayer` 包在 Router 外层调用：
/// `Router::layer` 的中间件在路由匹配之后才运行，那时再改 URI 已经来不及。
pub fn normalize_request_uri(mut req: Request) -> Request {
    let original_path = req.uri().path().to_string();
    let path = normalize_path(&original_path);
    if path != original_path {
        let mut parts = req.uri().clone().into_parts();
        let target = match req.uri().query() {
            Some(q) => format!("{}?{}", path, q),
            None => path.clone(),
        };
        if let Ok(pq) = target.parse::<PathAndQuery>() {
            parts.path_and_query = Some(pq);
            if let Ok(uri) = Uri::from_parts(parts) {
                *req.uri_mut() = uri;
            }
        }
    }
    req
}

pub async fn guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let host_header = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cfg = &state.cfg;
    if !host_allowed(&cfg.allowed_hosts, &host_header) {
        // Host 不在 ALLOWED_HOSTS：400 页只带 nosniff / Referrer-Policy，不带 XFO 与 CSP。
        let mut resp = (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<!doctype html>\n<html lang=\"zh-CN\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>400 请求无效</title>\n</head>\n<body>\n  <h1>400 请求无效</h1>\n  <p>Host 不在允许列表中。</p>\n</body>\n</html>\n",
        )
            .into_response();
        let h = resp.headers_mut();
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        h.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        );
        return resp;
    }
    // 对齐 Django 的 request.is_secure()：Python 生产版由 gunicorn 按 X-Forwarded-Proto 决定
    // （BEHIND_PROXY 时 Django 也直接读该头）。HTTPS=1 只代表“部署在 TLS 之后”，并不是每条
    // 请求都算安全；拿不到 https 的转发头时 SECURE_SSL_REDIRECT 会 301，而不会放行明文。
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let secure = is_secure_request(
        cfg.behind_proxy,
        cfg.internal_proxy,
        req.headers(),
        peer,
        &cfg.trusted_proxy_cidrs,
    );
    // SecurityMiddleware：非安全请求 301 到 https，/api/health 豁免（探活走内网 http）。
    if cfg.secure_ssl_redirect && !secure && path != "/api/health" && path != "/api/health/" {
        let host = if host_header.is_empty() {
            "localhost".to_string()
        } else {
            host_header.clone()
        };
        let mut location = format!("https://{}{}", host, path);
        if let Some(q) = req.uri().query() {
            location.push('?');
            location.push_str(q);
        }
        let mut resp = StatusCode::MOVED_PERMANENTLY.into_response();
        if let Ok(v) = HeaderValue::from_str(&location) {
            resp.headers_mut().insert(header::LOCATION, v);
        }
        base_headers(resp.headers_mut(), cfg.debug);
        return resp;
    }
    // 与 Django 的 DATA_UPLOAD_MAX_MEMORY_SIZE 一致：超过 10MB 的请求体在读入内存前就拒绝，
    // 不再像以前那样整体读进内存（上限 32MB）后才由业务处理。
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let body_method = !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    if body_method && declared.map(|n| n > MAX_REQUEST_BODY).unwrap_or(false) {
        let mut resp = StatusCode::BAD_REQUEST.into_response();
        base_headers(resp.headers_mut(), cfg.debug);
        return resp;
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    if path.starts_with("/console/") {
        h.entry(header::CONTENT_SECURITY_POLICY)
            .or_insert_with(|| HeaderValue::from_static(CONSOLE_CSP));
    } else if is_web_path(&path) {
        h.entry(header::CONTENT_SECURITY_POLICY)
            .or_insert_with(|| HeaderValue::from_static(WEB_CSP));
    }
    base_headers(h, cfg.debug);
    if is_web_path(&path) {
        h.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
    } else {
        h.entry(header::X_FRAME_OPTIONS)
            .or_insert_with(|| HeaderValue::from_static("DENY"));
    }
    // security_headers.py：settings.HTTPS 或 request.is_secure() 任一成立就发 HSTS。
    if cfg.https || secure {
        let mut value = if cfg.hsts_seconds > 0 {
            format!("max-age={}", cfg.hsts_seconds)
        } else {
            // security_headers.py 的 setdefault：HTTPS 部署但显式关掉 HSTS 时仍补一年。
            "max-age=31536000".to_string()
        };
        if cfg.hsts_seconds > 0 && cfg.https {
            value.push_str("; includeSubDomains; preload");
        }
        if let Ok(v) = HeaderValue::from_str(&value) {
            h.entry(header::STRICT_TRANSPORT_SECURITY).or_insert(v);
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn secure_request_requires_trusted_proxy_and_https_proto() {
        let mut h = HeaderMap::new();
        let peer: Option<IpAddr> = Some("127.0.0.1".parse().unwrap());
        let trusted = pats(&["127.0.0.0/8", "10.0.0.0/8"]);
        assert!(!is_secure_request(false, false, &h, peer, &trusted));
        assert!(!is_secure_request(true, false, &h, peer, &trusted));
        h.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        assert!(!is_secure_request(true, false, &h, peer, &trusted));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https, http"));
        assert!(is_secure_request(true, false, &h, peer, &trusted));
        assert!(is_secure_request(false, true, &h, peer, &trusted));
        assert!(!is_secure_request(false, false, &h, peer, &trusted));
        // 直连对端不是可信代理（公网地址 / 拿不到）时，X-Forwarded-Proto 一律不采信。
        let public: Option<IpAddr> = Some("203.0.113.7".parse().unwrap());
        assert!(!is_secure_request(true, true, &h, public, &trusted));
        assert!(!is_secure_request(true, true, &h, None, &trusted));
    }

    #[test]
    fn host_matching_follows_reference_rules() {
        let p = pats(&["127.0.0.1", "localhost", "[::1]", ".example.com"]);
        assert!(host_allowed(&p, "127.0.0.1:21114"));
        assert!(host_allowed(&p, "LOCALHOST"));
        assert!(host_allowed(&p, "[::1]:21114"));
        assert!(host_allowed(&p, "example.com"));
        assert!(host_allowed(&p, "a.b.example.com:8443"));
        assert!(!host_allowed(&p, "evil.com"));
        assert!(!host_allowed(&p, "notexample.com"));
        assert!(host_allowed(&pats(&["*"]), "anything"));
        assert!(host_allowed(&p, "localhost."));
        assert!(!host_allowed(&p, "localhost:abc"));
        assert!(!host_allowed(&p, "localhost:80:90"));
        assert!(!host_allowed(&p, ""));
        assert!(!host_allowed(&p, "exa mple.com"));
        assert!(!host_allowed(&p, "[::1"));
    }

    #[test]
    fn normalize_path_follows_wsgi_server_behaviour() {
        assert_eq!(normalize_path("//api/health"), "/api/health");
        assert_eq!(normalize_path("///api/health"), "/api/health");
        // 只折叠开头的斜杠（waitress/http.server 只做这一处）。
        assert_eq!(normalize_path("//api//health"), "/api//health");
        // WSGI 会解码 %2F，从而切出新的路径段。
        assert_eq!(normalize_path("/api/health%2f"), "/api/health/");
        assert_eq!(normalize_path("/api/health%2F"), "/api/health/");
        // 其它转义保持原样，留给路由里的 Path 提取器解码。
        assert_eq!(normalize_path("/a%20b"), "/a%20b");
    }

    #[test]
    fn normalize_request_uri_rewrites_path_and_keeps_query() {
        let req = Request::builder()
            .uri("//api/health%2f?x=1")
            .body(axum::body::Body::empty())
            .unwrap();
        let out = normalize_request_uri(req);
        assert_eq!(out.uri().path(), "/api/health/");
        assert_eq!(out.uri().query(), Some("x=1"));
        let req = Request::builder()
            .uri("/api/health")
            .body(axum::body::Body::empty())
            .unwrap();
        let out = normalize_request_uri(req);
        assert_eq!(out.uri().path(), "/api/health");
    }
}
