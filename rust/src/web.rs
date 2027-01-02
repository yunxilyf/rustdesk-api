//! 静态资源托管：/console/ 入口页、/static/ 资源、/web/ 网页远控（无 nginx 时由服务端兜底鉴权）。

use crate::auth;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::Response;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

fn mime_for(path: &FsPath) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "eot" => "application/vnd.ms-fontobject",
        "otf" => "font/otf",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        "xml" => "application/xml",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// 对齐 `posixpath.normpath`：折叠 `.`、解析能消掉的 `..`，保留前部越界的 `..`。
fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(last) if *last != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let body = out.join("/");
    if rooted {
        format!("/{}", body)
    } else if body.is_empty() {
        ".".to_string()
    } else {
        body
    }
}

enum StaticOutcome {
    File(Vec<u8>, PathBuf),
    NotFound,
    /// 对应 Django `SuspiciousFileOperation`：路径逃出 document_root，Django 兜底成 400 页。
    Suspicious,
}

/// 模拟 Django `django.views.static.serve` + `safe_join` 的路径解析：先 `posixpath.normpath`，
/// 再 `join(document_root, path)`；越界（`..`、绝对路径、盘符、Windows 反斜杠）按 400 处理，
/// 落在根内但不存在或为目录则 404。
fn resolve_static(root: &FsPath, rel: &str) -> StaticOutcome {
    if rel.contains('\0') {
        return StaticOutcome::NotFound;
    }
    let mut norm = posix_normpath(rel);
    norm = norm.trim_start_matches('/').to_string();
    if norm == "." {
        return StaticOutcome::NotFound;
    }
    if cfg!(windows) {
        // Windows 的 os.path.join 把反斜杠当分隔符，并识别盘符 / 根路径。
        if norm.starts_with('\\') || FsPath::new(&norm).is_absolute() {
            return StaticOutcome::Suspicious;
        }
        norm = norm.replace('\\', "/");
        let mut out: Vec<&str> = Vec::new();
        for seg in norm.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if out.pop().is_none() {
                        return StaticOutcome::Suspicious;
                    }
                }
                s => out.push(s),
            }
        }
        norm = out.join("/");
        if norm.is_empty() {
            return StaticOutcome::NotFound;
        }
    } else if norm == ".." || norm.starts_with("../") {
        return StaticOutcome::Suspicious;
    }
    let Ok(root_canon) = root.canonicalize() else {
        return StaticOutcome::NotFound;
    };
    let Ok(canon) = root_canon.join(&norm).canonicalize() else {
        return StaticOutcome::NotFound;
    };
    // 指向根目录之外的符号链接也按越界处理（Django 只做词法校验，这里更严格）。
    if !canon.starts_with(&root_canon) {
        return StaticOutcome::Suspicious;
    }
    let is_file = std::fs::metadata(&canon)
        .map(|m| m.is_file())
        .unwrap_or(false);
    if !is_file {
        return StaticOutcome::NotFound;
    }
    match std::fs::read(&canon) {
        Ok(bytes) => StaticOutcome::File(bytes, canon),
        Err(_) => StaticOutcome::NotFound,
    }
}

/// Django 未捕获 `SuspiciousFileOperation` 时的 400 页（DEBUG 关闭）。
fn bad_request() -> Response {
    let html = "<!doctype html>\n<html lang=\"zh-CN\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>400 请求无效</title>\n</head>\n<body>\n  <h1>400 请求无效</h1>\n  <p>路径非法。</p>\n</body>\n</html>\n";
    let mut resp = file_response(html.as_bytes().to_vec(), "text/html; charset=utf-8");
    *resp.status_mut() = StatusCode::BAD_REQUEST;
    resp
}

fn not_found() -> Response {
    let mut resp = Response::new(Body::from("Not Found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn file_response(bytes: Vec<u8>, mime: &str) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    resp
}

/// 原 Python 版 的 CsrfViewMiddleware 对所有非 csrf_exempt 视图生效；/console/、/web/、/static/ 这些
/// 直接 serve 的视图没有豁免，非安全方法缺有效 CSRF 令牌时 原 Python 版 回 403 HTML。
fn csrf_html_guard(state: &AppState, req: &Request) -> Option<Response> {
    let method = req.method();
    if matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    ) {
        return None;
    }
    let headers = req.headers();
    let session = auth::session_from_headers(state, headers);
    if auth::csrf_valid(method, headers, session.as_ref()) {
        return None;
    }
    let html = "<!doctype html>\n<html lang=\"zh-CN\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>403 禁止访问</title>\n</head>\n<body>\n  <h1>403 禁止访问</h1>\n  <p>CSRF 校验失败，请求已中止。</p>\n</body>\n</html>\n";
    let mut resp = file_response(html.as_bytes().to_vec(), "text/html; charset=utf-8");
    *resp.status_mut() = StatusCode::FORBIDDEN;
    Some(resp)
}

/// /console/ ：返回控制台构建产物 index.html；未构建时给出提示页（与 原 Python 版 console_index 对齐）。
pub async fn console_index(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Some(resp) = csrf_html_guard(&state, &req) {
        return resp;
    }
    let index_path = state.cfg.static_root.join("console").join("index.html");
    // 对应 原 Python 版 @ensure_csrf_cookie：页面本身不带 token，浏览器靠这里种下的 csrftoken Cookie 发 X-CSRFToken。
    let has_csrf = auth::cookies(req.headers())
        .get("csrftoken")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let with_csrf = |mut resp: Response| -> Response {
        if !has_csrf {
            let token = crate::crypto::generate_token();
            let mut c = format!(
                "csrftoken={}; Path=/; SameSite=Lax; Max-Age=31449600",
                token
            );
            if state.cfg.csrf_cookie_secure {
                c.push_str("; Secure");
            }
            if let Ok(v) = HeaderValue::from_str(&c) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
        }
        resp
    };
    match std::fs::read(&index_path) {
        Ok(bytes) => {
            let mut resp = file_response(bytes, "text/html; charset=utf-8");
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
            );
            resp.headers_mut()
                .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
            with_csrf(resp)
        }
        Err(_) => {
            let html = "<html><body style=\"font-family:sans-serif;padding:40px\">\
<h3>控制台尚未构建</h3>\
<p>请在项目目录执行 <code>npm --prefix frontend ci</code>，然后运行 <code>npm --prefix frontend run build</code>。</p></body></html>";
            with_csrf(file_response(
                html.as_bytes().to_vec(),
                "text/html; charset=utf-8",
            ))
        }
    }
}

pub async fn console_redirect(_req: Request) -> Response {
    // 原 Python 版 的 APPEND_SLASH 对缺尾斜杠用 301（永久），/web 的 RedirectView 才是 302。
    moved_permanently("/console/")
}

/// 原 Python 版由 Django admin 提供 /admin 界面：/admin 缺尾斜杠由 APPEND_SLASH 301 到 /admin/。
pub async fn admin_redirect(_req: Request) -> Response {
    moved_permanently("/admin/")
}

/// /admin/ 未登录时与 Django admin 一样 302 到登录页（Rust 版随后把登录页落到控制台）。
pub async fn admin_index(_req: Request) -> Response {
    redirect("/admin/login/?next=/admin/")
}

/// Rust 版不提供 Django admin 界面，/admin/login/ 直接进入管理控制台。
pub async fn admin_login(_req: Request) -> Response {
    redirect("/console/")
}

fn moved_permanently(location: &str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::MOVED_PERMANENTLY;
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

fn redirect(location: &str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

/// /static/{*path} ：直接提供静态资源（无鉴权，与 原 Python 版 static serve 一致）。
pub async fn static_file(
    State(state): State<Arc<AppState>>,
    Path(rel): Path<String>,
    req: Request,
) -> Response {
    if let Some(resp) = csrf_html_guard(&state, &req) {
        return resp;
    }
    match resolve_static(&state.cfg.static_root, &rel) {
        StaticOutcome::File(bytes, path) => file_response(bytes, mime_for(&path)),
        StaticOutcome::NotFound => not_found(),
        StaticOutcome::Suspicious => bad_request(),
    }
}

/// /web ：补斜杠跳转。
pub async fn web_redirect(_req: Request) -> Response {
    redirect("/web/")
}

/// /web/{*path} ：独立部署时校验控制台会话后提供网页远控静态文件。
pub async fn webclient_file(
    State(state): State<Arc<AppState>>,
    Path(rel): Path<String>,
    req: Request,
) -> Response {
    if let Some(resp) = csrf_html_guard(&state, &req) {
        return resp;
    }
    let headers = req.headers().clone();
    if auth::current_console_user(&state, &headers).is_none() {
        return redirect("/console/?next=/web/");
    }
    let mut rel = rel;
    if rel.is_empty() || rel == "/" {
        rel = "index.html".to_string();
    }
    serve_webclient(&state, &rel)
}

/// /web/ ：根路径直接给 index.html（通配路由在空路径上不匹配，单独注册）。
pub async fn webclient_index(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    if auth::current_console_user(&state, &headers).is_none() {
        return redirect("/console/?next=/web/");
    }
    serve_webclient(&state, "index.html")
}

fn serve_webclient(state: &AppState, rel: &str) -> Response {
    let rel = rel.trim_start_matches('/').to_string();
    let root = state.cfg.webclient_root.clone();
    match resolve_static(&root, &rel) {
        StaticOutcome::File(bytes, path) => {
            let mut resp = file_response(bytes, mime_for(&path));
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(webclient_cache_control(&rel)),
            );
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("same-origin"),
            );
            resp
        }
        StaticOutcome::NotFound => not_found(),
        StaticOutcome::Suspicious => bad_request(),
    }
}

/// 网页远控静态文件的缓存策略：站点默认 `no-store`（升级整目录替换，避免旧资源滞留）；
/// 只有 `fonts/` 例外 —— 字体文件名带内容哈希、单个中文字体 10 MB，每次刷新重新下载会让
/// 中文在慢网络上长时间显示为方块，因此允许浏览器长期缓存。与 deploy/nginx.conf.template 的
/// `location /web/fonts/` 保持一致。
fn webclient_cache_control(rel: &str) -> &'static str {
    if rel.starts_with("fonts/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    }
}

/// /web-login：已登录跳 /web/，未登录跳控制台登录页；顺手清掉遗留的 rdweb Cookie。
pub async fn webclient_login(State(state): State<Arc<AppState>>, req: Request) -> Response {
    if let Some(resp) = csrf_html_guard(&state, &req) {
        return resp;
    }
    let headers = req.headers().clone();
    if auth::current_console_user(&state, &headers).is_none() {
        return redirect("/console/?next=/web/");
    }
    let mut resp = redirect("/web/");
    if auth::cookies(&headers).contains_key("rdweb") {
        resp.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_static("rdweb=; Path=/; Max-Age=0"),
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_normpath_matches_python() {
        assert_eq!(posix_normpath(""), ".");
        assert_eq!(posix_normpath("a/./b"), "a/b");
        assert_eq!(posix_normpath("a/../b"), "b");
        assert_eq!(posix_normpath("../a"), "../a");
        assert_eq!(posix_normpath("a/../../b"), "../b");
        assert_eq!(posix_normpath("a/.."), ".");
        assert_eq!(posix_normpath("/a/../b"), "/b");
        assert_eq!(posix_normpath("/"), "/");
        // 反斜杠不是 POSIX 分隔符。
        assert_eq!(posix_normpath("console\\index.html"), "console\\index.html");
    }

    #[test]
    fn webclient_fonts_are_long_cached_others_no_store() {
        assert_eq!(
            webclient_cache_control("fonts/notosanssc/v36/k3k.ttf"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(webclient_cache_control("main.dart.js"), "no-store");
        assert_eq!(webclient_cache_control("index.html"), "no-store");
        // 前缀必须在目录边界上匹配，避免 fontsX/ 之类被误判。
        assert_eq!(webclient_cache_control("fonts-x/a.ttf"), "no-store");
    }

    #[test]
    fn resolve_static_matches_django_safe_join() {
        let root = FsPath::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("static-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("console")).unwrap();
        std::fs::write(root.join("console").join("index.html"), b"hi").unwrap();
        assert!(matches!(
            resolve_static(&root, "console/index.html"),
            StaticOutcome::File(_, _)
        ));
        assert!(matches!(
            resolve_static(&root, "console/./index.html"),
            StaticOutcome::File(_, _)
        ));
        assert!(matches!(
            resolve_static(&root, "../Cargo.toml"),
            StaticOutcome::Suspicious
        ));
        assert!(matches!(
            resolve_static(&root, "console/../../Cargo.toml"),
            StaticOutcome::Suspicious
        ));
        assert!(matches!(
            resolve_static(&root, "missing.js"),
            StaticOutcome::NotFound
        ));
        // 目录不是文件 → 404。
        assert!(matches!(
            resolve_static(&root, "console"),
            StaticOutcome::NotFound
        ));
        if cfg!(windows) {
            // Windows 上 os.path.join 把反斜杠当分隔符，逃出根目录 → 400。
            assert!(matches!(
                resolve_static(&root, "..\\..\\Cargo.toml"),
                StaticOutcome::Suspicious
            ));
        } else {
            assert!(matches!(
                resolve_static(&root, "..\\x"),
                StaticOutcome::NotFound
            ));
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
