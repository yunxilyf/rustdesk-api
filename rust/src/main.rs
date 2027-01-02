//! rustdesk-api 2.0：Rust 重写版服务端入口。

mod api_ab;
mod api_client;
mod api_oidc;
mod auth;
mod cache;
mod config;
mod console_api;
mod crypto;
mod db;
mod migrate;
mod models;
mod req;
mod rotate;
mod security;
mod services;
mod standalone;
mod state;
mod tag_colors;
mod throttle;
mod util;
mod web;

use axum::routing::any;
use axum::{Router, ServiceExt};
use tower::Layer;

/// 对齐 原 Python 版 视图里的「请求方式错误！」405 JSON（/api/audit 的非 PUT 方法）。
async fn audit_method_not_allowed() -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        "{\"error\":\"请求方式错误！\"}",
    )
}
use state::AppState;
use std::net::SocketAddr;
use std::sync::Arc;

macro_rules! route {
    ($r:expr, $path:expr, $handler:expr) => {
        $r = $r
            .route($path, any($handler))
            .route(concat!($path, "/"), any($handler));
    };
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let mut r = Router::new();
    // ---- 客户端 API（37 组契约）----
    route!(r, "/api/health", api_client::health);
    route!(r, "/api/webclient/auth", api_client::webclient_auth);
    r = r.route(
        "/api/webclient/config.js",
        any(api_client::webclient_config),
    );
    route!(r, "/api/login-options", api_client::login_options);
    route!(r, "/api/login", api_client::login);
    route!(r, "/api/logout", api_client::logout);
    route!(r, "/api/currentUser", api_client::current_user);
    route!(r, "/api/ab/personal", api_ab::ab_personal);
    route!(r, "/api/ab/settings", api_ab::ab_settings);
    route!(r, "/api/ab/shared/profiles", api_ab::ab_shared_profiles);
    route!(r, "/api/ab/peers", api_ab::ab_peers);
    route!(r, "/api/ab/peer/add/{guid}", api_ab::ab_peer_add);
    route!(r, "/api/ab/peer/update/{guid}", api_ab::ab_peer_update);
    route!(r, "/api/ab/peer/{guid}", api_ab::ab_peer_delete);
    route!(r, "/api/ab/tags/{guid}", api_ab::ab_tags);
    route!(r, "/api/ab/tag/add/{guid}", api_ab::ab_tag_add);
    route!(r, "/api/ab/tag/rename/{guid}", api_ab::ab_tag_rename);
    route!(r, "/api/ab/tag/update/{guid}", api_ab::ab_tag_update);
    route!(r, "/api/ab/tag/{guid}", api_ab::ab_tag_delete);
    route!(r, "/api/ab/get", api_client::ab_get);
    route!(r, "/api/ab", api_client::ab_legacy);
    route!(r, "/api/users", api_ab::client_users);
    route!(r, "/api/peers/online", api_ab::peers_online);
    route!(r, "/api/peers", api_ab::peers);
    route!(r, "/api/device-group/accessible", api_ab::device_groups);
    route!(r, "/api/sysinfo_ver", api_client::sysinfo_ver);
    route!(r, "/api/sysinfo", api_client::sysinfo);
    route!(r, "/api/heartbeat", api_client::heartbeat);
    route!(r, "/api/audit/conn/active", api_ab::audit_active);
    // Python api/urls.py 只认 conn|file|alarm 三种 kind；其它 kind 是 404，不是「收下再说」。
    route!(r, "/api/audit/conn", api_client::audit);
    route!(r, "/api/audit/file", api_client::audit);
    route!(r, "/api/audit/alarm", api_client::audit);
    // /api/audit 在 原 Python 版 只映射到 audit_note（仅 PUT）；其它方法回 405 JSON，而不是当审计上报处理。
    r = r
        .route(
            "/api/audit",
            axum::routing::put(api_client::audit_note).fallback(audit_method_not_allowed),
        )
        .route(
            "/api/audit/",
            axum::routing::put(api_client::audit_note).fallback(audit_method_not_allowed),
        );
    route!(r, "/api/switch-grant", api_client::switch_grant);
    route!(r, "/api/record", api_client::record_upload);
    route!(r, "/api/devices/cli", api_ab::devices_cli);
    route!(r, "/api/devices/deploy", api_ab::devices_deploy);
    // ---- 控制台 API ----
    console_api::mount(&mut r, &state);
    // ---- 旧版入口与首页 ----
    route!(r, "/api/user_action", api_client::user_action);
    r = r.route("/", any(api_client::index));
    // ---- 静态资源与网页远控 ----
    r = r
        .route("/console/", any(web::console_index))
        .route("/console", any(web::console_redirect));
    // 原 Python 版带 Django admin；Rust 版不提供 admin 界面，只对齐入口跳转并落到控制台。
    r = r
        .route("/admin", any(web::admin_redirect))
        .route("/admin/", any(web::admin_index))
        .route("/admin/login/", any(web::admin_login));
    r = r.route("/static/{*path}", any(web::static_file));
    r = r
        .route("/web", any(web::web_redirect))
        .route("/web/", any(web::webclient_index))
        .route("/web-login", any(web::webclient_login))
        .route("/web/rd-config.js", any(api_client::webclient_config))
        .route("/web/{*path}", any(web::webclient_file));
    r = api_oidc::mount(r);
    // 安全响应头 / ALLOWED_HOSTS / HTTPS 重定向：最外层，覆盖全部路由（含静态与 404）。
    let r = r.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        security::guard,
    ));
    r.with_state(state)
}

#[tokio::main]
async fn main() {
    // 子命令（容器入口 / 独立包工具）：render-nginx、install-web、cleanup-expired、--version。
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = standalone::cli_dispatch(&args) {
        std::process::exit(code);
    }
    // 独立运行版（--features standalone 或 RUSTDESK_STANDALONE=1）：先准备 data/secrets 与网页远控。
    let standalone_mode = standalone::enabled();
    if standalone_mode {
        if let Err(e) = standalone::bootstrap() {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    }
    let cfg = match config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };
    let pool = match db::init_pool(&cfg.db_path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };
    let secrets = crypto::SecretStore::new(
        &cfg.secret_key,
        &cfg.secret_encryption_key,
        &cfg.secret_encryption_old_keys,
    );
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        pool,
        secrets,
        cache: match cache::Cache::new(&cfg.cache_backend, &cfg.db_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("初始化缓存失败：{}", e);
                std::process::exit(1);
            }
        },
        http: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
    });
    // 路径归一化（折叠开头斜杠、解码 %2F）必须在路由之前改 URI，所以用 MapRequestLayer 包在 Router 外层。
    let app = tower::util::MapRequestLayer::new(security::normalize_request_uri)
        .layer(build_router(state.clone()));
    let addr: SocketAddr = match cfg.bind.parse() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("invalid BIND address: {}", cfg.bind);
            std::process::exit(1);
        }
    };
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            if standalone_mode {
                eprintln!(
                    "[rustdesk-api] 启动失败：端口 {} 可能已被占用（{}）",
                    addr.port(),
                    e
                );
            } else {
                eprintln!("bind {}: {}", addr, e);
            }
            std::process::exit(1);
        }
    };
    if standalone_mode {
        // 启动横幅、清理 data/setup_token、按需打开浏览器并启动 OIDC 过期记录清理循环。
        let local = listener.local_addr().unwrap_or(addr);
        standalone::on_ready(&state, local);
    } else {
        // 容器入口会导出 CLEANUP_INTERVAL_SECONDS；开发环境默认不启动后台清理。
        standalone::spawn_cleanup_loop(state.clone(), standalone::cleanup_interval(false));
        eprintln!("rustdesk-api 2.0 listening on http://{}", addr);
    }
    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    {
        eprintln!("server error: {}", e);
    }
}
