//! 环境变量与 .env 解析（对照 rustdesk_server_api/settings.py）。

use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    pub base_dir: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub log_dir: PathBuf,
    pub debug: bool,
    pub secret_key: String,
    pub secret_encryption_key: String,
    pub secret_encryption_old_keys: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub allow_registration: bool,
    pub web_setup_token: String,
    pub password_validation: bool,
    pub login_max_attempts: i64,
    pub login_lock_seconds: i64,
    pub login_ip_max_attempts: i64,
    pub systeminfo_rate_limit: i64,
    pub heartbeat_rate_limit: i64,
    pub audit_rate_limit: i64,
    pub heartbeat_device_touch_seconds: i64,
    pub token_ttl_seconds: i64,
    /// 令牌的绝对有效期（秒，自签发起算）。0 表示不限制；到期后即使仍在滑动续期也不
    /// 再延长，客户端必须重新登录，避免被盗令牌无限续期。
    pub token_absolute_ttl_seconds: i64,
    pub heartbeat_token_refresh_seconds: i64,
    pub register_max_per_hour: i64,
    pub setup_max_per_hour: i64,
    pub device_online_seconds: i64,
    pub auto_bind_on_login: bool,
    pub sysinfo_allow_presets: bool,
    pub oidc_issuer: String,
    pub oidc_client_id: String,
    pub oidc_client_secret: String,
    pub oidc_redirect_uri: String,
    pub oidc_scopes: String,
    pub oidc_button_label: String,
    pub oidc_username_claim: String,
    pub oidc_auto_create: bool,
    pub oidc_max_per_hour: i64,
    pub oidc_client_flow: bool,
    pub id_server: String,
    pub api_server: String,
    pub relay_server: String,
    pub rustdesk_key: String,
    pub webclient_root: PathBuf,
    pub record_root: PathBuf,
    pub static_root: PathBuf,
    pub https: bool,
    pub behind_proxy: bool,
    pub internal_proxy: bool,
    pub trusted_proxy_count: Option<i64>,
    pub trusted_proxy_cidrs: Vec<String>,
    pub secure_ssl_redirect: bool,
    pub session_cookie_secure: bool,
    pub csrf_cookie_secure: bool,
    pub session_cookie_age: i64,
    pub hsts_seconds: i64,
    pub health_token: String,
    pub bind: String,
    pub cache_backend: String,
}

impl std::fmt::Debug for Config {
    // 手写 Debug：密钥、部署令牌、签名密钥不得出现在日志或崩溃信息里。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("base_dir", &self.base_dir)
            .field("data_dir", &self.data_dir)
            .field("db_path", &self.db_path)
            .field("log_dir", &self.log_dir)
            .field("debug", &self.debug)
            .field("secret_key", &"<redacted>")
            .field("secret_encryption_key", &"<redacted>")
            .field(
                "secret_encryption_old_keys",
                &format!("<{} redacted>", self.secret_encryption_old_keys.len()),
            )
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allow_registration", &self.allow_registration)
            .field("web_setup_token", &"<redacted>")
            .field("oidc_client_secret", &"<redacted>")
            .field("health_token", &"<redacted>")
            .field("trusted_proxy_cidrs", &self.trusted_proxy_cidrs)
            .field("bind", &self.bind)
            .finish_non_exhaustive()
    }
}

struct Env {
    file_values: HashMap<String, String>,
}

/// 读取 KEY=VALUE 形式的 .env 文件（不覆盖已存在的环境变量），对照 env.load_env_file。
/// 独立运行版在解析配置前调用它加载可执行文件旁的 .env。
pub fn load_env_file(path: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let text = text.trim_start_matches('\u{feff}');
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || std::env::var(key).is_ok() {
            continue;
        }
        let value = value.trim();
        let bytes = value.as_bytes();
        let value = if bytes.len() >= 2
            && (bytes[0] == b'"' || bytes[0] == b'\'')
            && bytes[0] == bytes[bytes.len() - 1]
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        std::env::set_var(key, value);
    }
}

impl Env {
    fn load() -> Env {
        let mut file_values = HashMap::new();
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let data = std::env::var("DATA_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| base.clone());
        for p in [base.join(".env"), data.join(".env")] {
            if let Ok(text) = std::fs::read_to_string(&p) {
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let Some((k, v)) = line.split_once('=') else {
                        continue;
                    };
                    let k = k.trim().to_string();
                    let mut v = v.trim().to_string();
                    if v.len() >= 2 {
                        let b = v.as_bytes();
                        if (b[0] == b'"' && b[v.len() - 1] == b'"')
                            || (b[0] == b'\'' && b[v.len() - 1] == b'\'')
                        {
                            v = v[1..v.len() - 1].to_string();
                        }
                    }
                    // Python env.py 只补「进程环境里还没有」的键，且 settings.py 先读
                    // BASE_DIR/.env 再读 DATA_DIR/.env，所以 base 的优先级更高。
                    if std::env::var(&k).is_err() && !file_values.contains_key(&k) {
                        file_values.insert(k, v);
                    }
                }
            }
        }
        Env { file_values }
    }
    fn get(&self, name: &str) -> Option<String> {
        match std::env::var(name) {
            Ok(v) => Some(v),
            Err(_) => self.file_values.get(name).cloned(),
        }
    }
    fn str(&self, name: &str, default: &str) -> String {
        self.get(name)
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| default.to_string())
    }
    fn bool(&self, name: &str, default: bool) -> bool {
        match self.get(name) {
            None => default,
            Some(raw) => match raw.trim().to_lowercase().as_str() {
                "1" | "true" | "yes" | "y" | "on" => true,
                "0" | "false" | "no" | "n" | "off" | "" => false,
                _ => default,
            },
        }
    }
    fn int(&self, name: &str, default: i64) -> i64 {
        match self.get(name) {
            // Python int() 接受数字之间的下划线（1_000）。
            Some(raw) => raw
                .trim()
                .replace('_', "")
                .parse::<i64>()
                .unwrap_or(default),
            None => default,
        }
    }
    fn list(&self, name: &str, default: &[&str]) -> Vec<String> {
        match self.get(name) {
            None => default.iter().map(|s| s.to_string()).collect(),
            Some(raw) => raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }
}

pub fn valid_secret_key(value: &str) -> bool {
    use sha2::{Digest, Sha256};
    if value.chars().count() < 50 {
        return false;
    }
    let distinct: std::collections::HashSet<char> = value.chars().collect();
    if distinct.len() < 10 {
        return false;
    }
    if value.starts_with("django-insecure-") {
        return false;
    }
    let lowered = value.to_lowercase();
    for word in [
        "changeme",
        "change-me",
        "secret-key",
        "secretkey",
        "password",
    ] {
        if lowered.contains(word) {
            return false;
        }
    }
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(digest) != "7cdea2def2fe4cd893bb70a43bc9623706c42d06e5b3cad206eb67ce5b0c46da"
}

fn random_secret() -> String {
    use rand::Rng;
    const CHARS: &[u8] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*(-_=+)";
    let mut rng = rand::thread_rng();
    (0..50)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let env = Env::load();
        let base_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let data_dir = {
            let d = env.str("DATA_DIR", "");
            if d.is_empty() {
                base_dir.clone()
            } else {
                PathBuf::from(d)
            }
        };
        let debug = env.bool("DEBUG", false);
        let mut secret_key = env.str("SECRET_KEY", "");
        if debug && secret_key.is_empty() {
            secret_key = random_secret();
        } else if !valid_secret_key(&secret_key) {
            return Err(
                "SECRET_KEY 必须是至少 50 位的随机字符串，且不能使用旧版默认值。".to_string(),
            );
        }
        let secret_encryption_key = env.str("SECRET_ENCRYPTION_KEY", "");
        if !secret_encryption_key.is_empty() && !valid_secret_key(&secret_encryption_key) {
            return Err(
                "SECRET_ENCRYPTION_KEY 必须是至少 50 位、字符种类不少于 10 种的独立随机密钥。"
                    .to_string(),
            );
        }
        let old_keys: Vec<String> = env
            .list("SECRET_ENCRYPTION_OLD_KEYS", &[])
            .into_iter()
            .filter(|k| valid_secret_key(k))
            .collect();
        if env
            .list("SECRET_ENCRYPTION_OLD_KEYS", &[])
            .iter()
            .any(|k| !valid_secret_key(k))
        {
            return Err(
                "SECRET_ENCRYPTION_OLD_KEYS 中存在长度不足或强度不够的旧主密钥。".to_string(),
            );
        }
        let https = env.bool("HTTPS", false);
        let behind_proxy = env.bool("BEHIND_PROXY", false);
        let internal_proxy = env.bool("INTERNAL_PROXY", false);
        let trusted_proxy_count = env
            .get("TRUSTED_PROXY_COUNT")
            .and_then(|v| {
                let v = v.trim().to_string();
                if v.chars().all(|c| c.is_ascii_digit()) && !v.is_empty() {
                    v.parse::<i64>().ok()
                } else {
                    None
                }
            })
            .map(|v| v.max(0));
        let webclient_root = {
            let d = env.str("WEBCLIENT_ROOT", "");
            if d.is_empty() {
                base_dir.join("webroot").join("web")
            } else {
                PathBuf::from(d)
            }
        };
        let record_root = {
            let d = env.str("RECORD_ROOT", "");
            if d.is_empty() {
                data_dir.join("records")
            } else {
                PathBuf::from(d)
            }
        };
        let static_root = {
            let d = env.str("STATIC_ROOT", "");
            if d.is_empty() {
                base_dir.join("static")
            } else {
                PathBuf::from(d)
            }
        };
        let log_dir = {
            let d = env.str("LOG_DIR", "");
            if d.is_empty() {
                data_dir.join("logs")
            } else {
                PathBuf::from(d)
            }
        };
        let bind = env.str("BIND_ADDR", "");
        // 对齐 settings.py：CACHE_URL 配了 Redis 时 Python 版用 django-redis；Rust 版只有 /
        // 进程内缓存，宁可启动失败也不静默降级（否则运维以为共享限流已生效）。
        let cache_url = env.str("CACHE_URL", "").trim().to_string();
        if cache_url.starts_with("redis://")
            || cache_url.starts_with("rediss://")
            || cache_url.starts_with("unix://")
        {
            return Err(
                "Rust 后端不支持 Redis 缓存（CACHE_URL）：请移除 CACHE_URL，或改用 CACHE_BACKEND=db / locmem".to_string(),
            );
        }
        let cache_backend = match env
            .str("CACHE_BACKEND", "db")
            .trim()
            .to_lowercase()
            .as_str()
        {
            "locmem" | "local" | "memory" => "locmem".to_string(),
            _ => "db".to_string(),
        };
        Ok(Config {
            db_path: data_dir.join("db").join("db.sqlite3"),
            data_dir,
            base_dir,
            log_dir,
            debug,
            secret_key,
            secret_encryption_key,
            secret_encryption_old_keys: old_keys,
            allowed_hosts: env.list("ALLOWED_HOSTS", &["127.0.0.1", "localhost", "[::1]"]),
            allow_registration: env.bool("ALLOW_REGISTRATION", false),
            web_setup_token: env.str("WEB_SETUP_TOKEN", ""),
            password_validation: env.bool("PASSWORD_VALIDATION", true),
            login_max_attempts: env.int("LOGIN_MAX_ATTEMPTS", 8),
            login_lock_seconds: env.int("LOGIN_LOCK_SECONDS", 300),
            login_ip_max_attempts: env.int("LOGIN_IP_MAX_ATTEMPTS", 30).max(1),
            systeminfo_rate_limit: env.int("SYSTEMINFO_RATE_LIMIT", 300),
            heartbeat_rate_limit: env.int("HEARTBEAT_RATE_LIMIT", 600),
            audit_rate_limit: env.int("AUDIT_RATE_LIMIT", 300),
            heartbeat_device_touch_seconds: env.int("HEARTBEAT_DEVICE_TOUCH_SECONDS", 120),
            token_ttl_seconds: env.int("TOKEN_TTL_SECONDS", 30 * 24 * 3600),
            token_absolute_ttl_seconds: env.int("TOKEN_ABSOLUTE_TTL_SECONDS", 90 * 24 * 3600),
            heartbeat_token_refresh_seconds: env.int("HEARTBEAT_TOKEN_REFRESH_SECONDS", 24 * 3600),
            register_max_per_hour: env.int("REGISTER_MAX_PER_HOUR", 10),
            setup_max_per_hour: env.int("SETUP_MAX_PER_HOUR", 10),
            device_online_seconds: env.int("DEVICE_ONLINE_SECONDS", 300),
            auto_bind_on_login: env.bool("AUTO_BIND_ON_LOGIN", false),
            sysinfo_allow_presets: env.bool("SYSINFO_ALLOW_PRESETS", false),
            oidc_issuer: env.str("OIDC_ISSUER", ""),
            oidc_client_id: env.str("OIDC_CLIENT_ID", ""),
            oidc_client_secret: env.str("OIDC_CLIENT_SECRET", ""),
            oidc_redirect_uri: env.str("OIDC_REDIRECT_URI", ""),
            oidc_scopes: env.str("OIDC_SCOPES", "openid profile email"),
            oidc_button_label: env.str("OIDC_BUTTON_LABEL", "OIDC"),
            oidc_username_claim: env.str("OIDC_USERNAME_CLAIM", "preferred_username"),
            oidc_auto_create: env.bool("OIDC_AUTO_CREATE", true),
            oidc_max_per_hour: env.int("OIDC_MAX_PER_HOUR", 60),
            oidc_client_flow: env.bool("OIDC_CLIENT_FLOW", false),
            id_server: env.str("ID_SERVER", ""),
            api_server: env.str("API_SERVER", ""),
            relay_server: env.str("RELAY_SERVER", ""),
            rustdesk_key: env.str("RUSTDESK_KEY", ""),
            webclient_root,
            record_root,
            static_root,
            https,
            behind_proxy,
            internal_proxy,
            trusted_proxy_count,
            trusted_proxy_cidrs: env.list(
                "TRUSTED_PROXY_CIDRS",
                &[
                    "127.0.0.0/8",
                    "10.0.0.0/8",
                    "172.16.0.0/12",
                    "192.168.0.0/16",
                    "::1/128",
                    "fc00::/7",
                ],
            ),
            secure_ssl_redirect: env.bool("SECURE_SSL_REDIRECT", https),
            session_cookie_secure: env.bool("SESSION_COOKIE_SECURE", https),
            csrf_cookie_secure: env.bool("CSRF_COOKIE_SECURE", https),
            session_cookie_age: env.int("SESSION_COOKIE_AGE", 1209600),
            hsts_seconds: env.int("SECURE_HSTS_SECONDS", if https { 31536000 } else { 0 }),
            health_token: env.str("HEALTH_TOKEN", ""),
            bind: if bind.is_empty() {
                "127.0.0.1:21114".to_string()
            } else {
                bind
            },
            cache_backend,
        })
    }
}

pub const APP_VERSION: &str = "v2.0.0";
