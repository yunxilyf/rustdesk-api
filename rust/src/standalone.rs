//! 独立运行版（免安装包）与容器入口的辅助逻辑，对照 deploy/standalone.py 与 deploy/entrypoint.sh。
//!
//! 打包版以 `--features standalone` 编译：可执行文件旁的 `data/` 存数据库、录像与日志，
//! `secrets/` 存自动生成的密钥，首次启动把随包的网页远控解压到 `data/webroot/web`。
//! 同时提供容器入口脚本需要的子命令：`render-nginx`、`install-web`、`cleanup-expired`。

use crate::config;
use crate::crypto;
use crate::state::AppState;
use flate2::read::GzDecoder;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// 是否启用独立运行版引导：编译特性 `standalone` 默认开启，可用 RUSTDESK_STANDALONE=0/1 覆盖。
pub fn enabled() -> bool {
    match std::env::var("RUSTDESK_STANDALONE")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1") | Some("true") | Some("yes") | Some("on") => true,
        Some("0") | Some("false") | Some("no") | Some("off") => false,
        _ => cfg!(feature = "standalone"),
    }
}

/// 可执行文件所在目录（独立包里 data/、secrets/、deploy/、static/ 都相对它）。
pub fn app_home() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn abs_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 探测本机局域网 IP（UDP 路由探测，不实际发包）。
pub fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip().to_string();
    if ip.starts_with("127.") {
        None
    } else {
        Some(ip)
    }
}

fn hostname() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        let name = name.trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    if let Ok(text) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let name = text.trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    // macOS 没有 /proc：退回 hostname 命令（对应 Python 的 socket.gethostname()）。
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
    }
    String::new()
}

/// 独立包默认只接受本机、探测到的局域网 IP 与本机主机名，避免任意 Host 被反射。
pub fn default_allowed_hosts() -> String {
    let mut hosts: Vec<String> = vec!["127.0.0.1".into(), "localhost".into(), "[::1]".into()];
    if let Some(ip) = lan_ip() {
        if ip.contains(':') {
            hosts.push(format!("[{}]", ip));
        }
        hosts.push(ip);
    }
    let name = hostname();
    if !name.is_empty() {
        hosts.push(name.clone());
        hosts.push(format!("{}.local", name));
    }
    let mut out: Vec<String> = Vec::new();
    for h in hosts {
        if !out.contains(&h) {
            out.push(h);
        }
    }
    out.join(",")
}

/// 原子创建 0600 密钥文件；并发首启时只接受先写入磁盘的那一份。
fn read_or_create_secret<F: Fn() -> String>(path: &Path, factory: F) -> Result<String, String> {
    for _attempt in 0..3 {
        if let Ok(existing) = std::fs::read_to_string(path) {
            let existing = existing.trim().to_string();
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let value = factory();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(path) {
            Ok(mut handle) => {
                handle
                    .write_all(format!("{}\n", value).as_bytes())
                    .map_err(|e| format!("写入密钥文件 {} 失败：{}", path.display(), e))?;
                return Ok(value);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "[rustdesk-api] 无法读取或创建密钥文件 {}，请检查数据目录权限：{}",
                    path.display(),
                    e
                ));
            }
        }
    }
    Err(format!(
        "[rustdesk-api] 无法读取或创建密钥文件 {}，请检查数据目录权限。",
        path.display()
    ))
}

/// 把旧版 data/secret_key 移出备份目录，保留原值以免已有会话与密文失效。
/// 读取持久化的旧加密密钥（每行一个），重启后仍能解密旧主密钥下的密文。
fn read_old_keys(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn append_old_key(path: &Path, key: &str) -> std::io::Result<()> {
    if read_old_keys(path).iter().any(|k| k == key) {
        return Ok(());
    }
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    use std::io::Write;
    writeln!(file, "{}", key)
}

fn move_legacy_secret(old: &Path, new: &Path) {
    if !old.exists() {
        return;
    }
    if new.exists() {
        // 新密钥已生效时旧文件只是残留；删除它，避免继续随 data/ 备份泄露。
        let _ = std::fs::remove_file(old);
        return;
    }
    if std::fs::rename(old, new).is_err() {
        // 跨文件系统时才需要复制；先写新文件再删旧文件，避免中途丢失唯一副本。
        if let Ok(text) = std::fs::read_to_string(old) {
            if std::fs::write(new, text).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::remove_file(old);
            }
        }
    }
}

fn web_packages(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("rustdesk-web-") && n.ends_with(".tar.gz"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

fn verify_checksum(pkg: &Path) -> Result<(), String> {
    if !pkg.is_file() {
        // 与原 Python 版 install-web.sh 一致：先判安装包是否存在，再谈校验文件。
        return Err(format!("找不到安装包：{}", pkg.display()));
    }
    let checksum_path = PathBuf::from(format!("{}.sha256", pkg.display()));
    let Ok(text) = std::fs::read_to_string(&checksum_path) else {
        return Err("Web 客户端安装包缺少 SHA-256 校验文件".to_string());
    };
    let expected = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let data = std::fs::read(pkg).map_err(|e| format!("读取网页远控安装包失败：{}", e))?;
    if crypto::sha256_hex(&data) != expected {
        return Err("Web 客户端安装包 SHA-256 校验失败".to_string());
    }
    Ok(())
}

/// 归档内路径必须是普通相对路径：拒绝绝对路径、盘符、上级目录（对应 tarfile filter="data"）。
fn safe_entry_path(raw: &[u8]) -> Option<PathBuf> {
    if raw.is_empty() || raw[0] == b'/' || raw[0] == b'\\' {
        return None;
    }
    if raw.len() >= 2 && raw[1] == b':' {
        return None;
    }
    let text = String::from_utf8_lossy(raw);
    let mut out = PathBuf::new();
    for segment in text.split(['/', '\\']) {
        match segment {
            "" | "." => continue,
            ".." => return None,
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn set_perms(path: &Path, is_dir: bool, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 与 entrypoint.sh 的 chmod -R u=rwX,go=rX 一致：去掉组/其他写位与特殊位。
        let perms = if is_dir || mode & 0o100 != 0 {
            0o755
        } else {
            0o644
        };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(perms));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, is_dir, mode);
    }
}

/// 解压网页远控包到 dest：拒绝符号链接/硬链接/设备节点，路径不得逃出 dest。
fn extract_tar_gz(pkg: &Path, dest: &Path) -> Result<(), String> {
    let file = std::fs::File::open(pkg).map_err(|e| format!("打开网页远控安装包失败：{}", e))?;
    let decoder = GzDecoder::new(std::io::BufReader::new(file));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| format!("读取网页远控安装包失败：{}", e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("读取网页远控安装包失败：{}", e))?;
        let raw = entry.path_bytes().to_vec();
        let Some(rel) = safe_entry_path(&raw) else {
            return Err(format!(
                "不安全的归档路径：{}",
                String::from_utf8_lossy(&raw)
            ));
        };
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(format!("不安全的归档条目：{}", rel.display()));
        }
        let target = dest.join(&rel);
        let mode = entry.header().mode().unwrap_or(0o644);
        if kind.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("创建目录 {} 失败：{}", target.display(), e))?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建目录 {} 失败：{}", parent.display(), e))?;
            }
            let mut out = std::fs::File::create(&target)
                .map_err(|e| format!("写入 {} 失败：{}", target.display(), e))?;
            std::io::copy(&mut entry, &mut out)
                .map_err(|e| format!("写入 {} 失败：{}", target.display(), e))?;
        }
        set_perms(&target, kind.is_dir(), mode);
    }
    Ok(())
}

/// 首次运行时把镜像内置的网页远控包解压到 data/webroot/web。
fn ensure_webclient(home: &Path, data_dir: &Path) -> Result<PathBuf, String> {
    let web_root = data_dir.join("webroot").join("web");
    if web_root.join("index.html").exists() {
        return Ok(web_root);
    }
    let packages = web_packages(&home.join("deploy").join("web"));
    let Some(pkg) = packages.last() else {
        return Ok(web_root);
    };
    let parent = web_root
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or(data_dir.to_path_buf());
    std::fs::create_dir_all(&parent)
        .map_err(|e| format!("创建目录 {} 失败：{}", parent.display(), e))?;
    let staging = parent.join(".web.new");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("创建目录 {} 失败：{}", staging.display(), e))?;
    let result = (|| -> Result<(), String> {
        verify_checksum(pkg)?;
        extract_tar_gz(pkg, &staging)?;
        if web_root.exists() {
            std::fs::remove_dir_all(&web_root)
                .map_err(|e| format!("替换 {} 失败：{}", web_root.display(), e))?;
        }
        std::fs::rename(&staging, &web_root)
            .map_err(|e| format!("安装网页远控到 {} 失败：{}", web_root.display(), e))?;
        println!("[rustdesk-api] 已安装网页远控到 {}", web_root.display());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result?;
    Ok(web_root)
}

/// 容器入口的 install-web：把指定安装包解压到 <webroot>/web（已存在且非强制时跳过）。
pub fn install_web_package(pkg: &Path, webroot: &Path, force: bool) -> Result<bool, String> {
    let web_root = webroot.join("web");
    if !force && web_root.join("index.html").exists() {
        return Ok(false);
    }
    verify_checksum(pkg)?;
    std::fs::create_dir_all(webroot)
        .map_err(|e| format!("创建目录 {} 失败：{}", webroot.display(), e))?;
    let staging = webroot.join(format!(".web.new.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("创建目录 {} 失败：{}", staging.display(), e))?;
    let result = (|| -> Result<(), String> {
        extract_tar_gz(pkg, &staging)?;
        if web_root.exists() {
            std::fs::remove_dir_all(&web_root)
                .map_err(|e| format!("替换 {} 失败：{}", web_root.display(), e))?;
        }
        std::fs::rename(&staging, &web_root)
            .map_err(|e| format!("安装网页远控到 {} 失败：{}", web_root.display(), e))?;
        println!("[rustdesk-api] 已安装网页远控到 {}", web_root.display());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result?;
    Ok(true)
}

/// 启动前准备独立运行版环境：目录、密钥、网页远控与监听地址（对照 standalone._prepare_environment）。
pub fn bootstrap() -> Result<(), String> {
    let home = app_home();
    config::load_env_file(&home.join(".env"));
    let data_dir = abs_path(
        &env_nonempty("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("data")),
    );
    let secrets_dir = abs_path(
        &env_nonempty("SECRETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("secrets")),
    );
    let created = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&data_dir)?;
        std::fs::create_dir_all(&secrets_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700));
        }
        for sub in ["db", "records", "logs"] {
            std::fs::create_dir_all(data_dir.join(sub))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // 数据目录含数据库、备份与日志，只允许属主进入。
            let _ = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700));
            for sub in ["db", "records", "logs"] {
                let _ = std::fs::set_permissions(
                    data_dir.join(sub),
                    std::fs::Permissions::from_mode(0o700),
                );
            }
        }
        Ok(())
    })();
    if let Err(exc) = created {
        return Err(format!(
            "[rustdesk-api] 无法创建数据目录 {} 或密钥目录 {}：{}\n请检查路径是否存在、是否有写权限，或通过 DATA_DIR / SECRETS_DIR 指定其他目录。",
            data_dir.display(),
            secrets_dir.display(),
            exc
        ));
    }
    std::env::set_var("DATA_DIR", &data_dir);
    let web_root = ensure_webclient(&home, &data_dir)?;
    if env_nonempty("WEBCLIENT_ROOT").is_none() {
        std::env::set_var("WEBCLIENT_ROOT", &web_root);
    }
    if env_nonempty("STATIC_ROOT").is_none() {
        std::env::set_var("STATIC_ROOT", home.join("static"));
    }
    if env_nonempty("ALLOWED_HOSTS").is_none() {
        std::env::set_var("ALLOWED_HOSTS", default_allowed_hosts());
    }
    move_legacy_secret(
        &data_dir.join("secret_key"),
        &secrets_dir.join("secret_key"),
    );
    if env_nonempty("SECRET_KEY").is_none() {
        let key = read_or_create_secret(&secrets_dir.join("secret_key"), || {
            crypto::token_urlsafe(50)
        })?;
        std::env::set_var("SECRET_KEY", key);
    }
    let old_keys_file = secrets_dir.join("encryption_old_keys");
    if env_nonempty("SECRET_ENCRYPTION_KEY").is_none() {
        let encryption_file = secrets_dir.join("encryption_key");
        let encryption_existed = encryption_file.exists();
        let encryption_key = read_or_create_secret(&encryption_file, || crypto::token_urlsafe(50))?;
        std::env::set_var("SECRET_ENCRYPTION_KEY", &encryption_key);
        if !encryption_existed {
            // 旧版未单独配置加密密钥时由 SECRET_KEY 派生；把旧值写入轮换列表并落盘，
            // 否则升级后的下一次重启会丢失旧密钥，已有的 v2 密文无法解密。
            let previous = std::env::var("SECRET_KEY").unwrap_or_default();
            if !previous.is_empty() && previous != encryption_key {
                let _ = append_old_key(&old_keys_file, &previous);
            }
        }
    }
    // 环境变量与文件中的旧密钥合并：文件保证重启后仍可解密历史密文。
    let mut old_keys: Vec<String> = env_nonempty("SECRET_ENCRYPTION_OLD_KEYS")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for key in read_old_keys(&old_keys_file) {
        if !old_keys.iter().any(|k| k == &key) {
            old_keys.push(key);
        }
    }
    let current_key = std::env::var("SECRET_ENCRYPTION_KEY").unwrap_or_default();
    old_keys.retain(|k| !k.is_empty() && *k != current_key);
    if !old_keys.is_empty() {
        std::env::set_var("SECRET_ENCRYPTION_OLD_KEYS", old_keys.join(","));
    }
    // 首次初始化需要部署密钥，避免同一局域网内他人抢先创建管理员。
    if env_nonempty("WEB_SETUP_TOKEN").is_none() {
        let token =
            read_or_create_secret(&data_dir.join("setup_token"), || crypto::token_urlsafe(32))?;
        std::env::set_var("WEB_SETUP_TOKEN", token);
    }
    // 监听地址：独立包默认 0.0.0.0:21114（HOST / PORT 可覆盖），与 waitress 版一致。
    if env_nonempty("BIND_ADDR").is_none() {
        let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port_raw = std::env::var("PORT").unwrap_or_else(|_| "21114".to_string());
        let port: u16 = port_raw
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1)
            .ok_or_else(|| format!("[rustdesk-api] 启动失败：非法的 PORT：{}", port_raw))?;
        let host = host.trim();
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{}]", host)
        } else {
            host.to_string()
        };
        std::env::set_var("BIND_ADDR", format!("{}:{}", host, port));
    }
    Ok(())
}

/// 清理间隔（秒）：0 关闭；独立包默认 3600，其它形态需显式设置 CLEANUP_INTERVAL_SECONDS。
pub fn cleanup_interval(standalone_mode: bool) -> i64 {
    let default = if standalone_mode { 3600 } else { 0 };
    match std::env::var("CLEANUP_INTERVAL_SECONDS") {
        Ok(raw) => raw.trim().parse::<i64>().unwrap_or(default),
        Err(_) => default,
    }
}

/// 启动后台清理：对应 manage.py cleanup_expired_logins（独立包线程 / 容器后台循环）。
pub fn spawn_cleanup_loop(state: Arc<AppState>, interval_seconds: i64) {
    if interval_seconds <= 0 {
        return;
    }
    let interval = Duration::from_secs(interval_seconds as u64);
    tokio::spawn(async move {
        loop {
            let _ = crate::api_oidc::run_cleanup(&state.pool);
            tokio::time::sleep(interval).await;
        }
    });
}

fn has_desktop() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    for key in ["DISPLAY", "WAYLAND_DISPLAY"] {
        if env_nonempty(key).is_some() {
            return true;
        }
    }
    false
}

fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let quoted = format!("\"{}\"", url);
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &quoted])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let _ = url;
    }
}

#[cfg(windows)]
fn init_console_utf8() {
    // 英文 Windows 控制台默认 cp1252，必须先切到 UTF-8 再输出中文。
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
        fn SetConsoleCP(code_page: u32) -> i32;
    }
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }
}

#[cfg(not(windows))]
fn init_console_utf8() {}

/// 监听成功后：打印访问信息、清理部署密钥、按需打开浏览器并启动后台清理。
pub fn on_ready(state: &Arc<AppState>, addr: SocketAddr) {
    init_console_utf8();
    let port = addr.port();
    let console_url = format!("http://127.0.0.1:{}/console/", port);
    let lan_url = lan_ip()
        .map(|ip| format!("http://{}:{}/console/", ip, port))
        .unwrap_or_default();
    let needs_setup = match state.pool.get() {
        Ok(conn) => conn
            .query_row("SELECT EXISTS(SELECT 1 FROM api_userprofile)", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|n| n == 0)
            .unwrap_or(false),
        Err(_) => false,
    };
    if !needs_setup {
        // 初始化完成后不再保留部署密钥文件，也不把旧密钥继续留在环境里。
        let _ = std::fs::remove_file(state.cfg.data_dir.join("setup_token"));
        std::env::remove_var("WEB_SETUP_TOKEN");
    }
    let mut lines: Vec<String> = vec![
        String::new(),
        "=".repeat(64),
        "  RustDesk API Server 已启动".to_string(),
        format!("  控制台（本机）：  {}", console_url),
        format!(
            "  网页远控：        http://127.0.0.1:{}/web/  （需先登录控制台）",
            port
        ),
    ];
    if !lan_url.is_empty() {
        lines.push(format!("  控制台（局域网）：{}", lan_url));
    }
    if needs_setup {
        // 只显示密钥文件位置，不把部署密钥打到终端/日志里。
        lines.push(format!(
            "  初始化密钥文件：  {}（首次创建管理员时使用，勿外传）",
            state.cfg.data_dir.join("setup_token").display()
        ));
    }
    lines.push(format!(
        "  健康检查：        http://127.0.0.1:{}/api/health",
        port
    ));
    lines.push(format!(
        "  数据目录：        {}",
        state.cfg.data_dir.display()
    ));
    lines.push("  按 Ctrl+C 停止服务".to_string());
    lines.push("=".repeat(64));
    lines.push(String::new());
    println!("{}", lines.join("\n"));
    let _ = std::io::stdout().flush();
    let open_browser_env = std::env::var("OPEN_BROWSER")
        .unwrap_or_else(|_| "1".to_string())
        .to_lowercase();
    if !matches!(open_browser_env.as_str(), "0" | "false" | "no" | "off") {
        if has_desktop() {
            let url = console_url.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                open_browser(&url);
            });
        } else {
            println!("[rustdesk-api] 未检测到桌面环境，请手动用浏览器打开上面的控制台地址。");
        }
    }
    spawn_cleanup_loop(state.clone(), cleanup_interval(true));
}

// ---------------------------------------------------------------------------
// 容器入口子命令（对应 deploy/entrypoint.sh 里的内联 python 与安装步骤）
// ---------------------------------------------------------------------------

fn valid_port(name: &str, val: &str) -> Result<(), String> {
    let ok = !val.is_empty()
        && val.len() <= 5
        && val.chars().all(|c| c.is_ascii_digit())
        && val
            .parse::<u32>()
            .map(|n| (1..=65535).contains(&n))
            .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(format!(
            "[entrypoint] 非法的 {}：'{}'（需为 1~65535 整数）",
            name, val
        ))
    }
}

fn valid_hostport(name: &str, val: &str) -> Result<(), String> {
    let re = regex::Regex::new(r"^(?:[A-Za-z0-9._-]+|\[[0-9A-Fa-f:]+\])(?::[0-9]{1,5})?$")
        .expect("hostport regex");
    if re.is_match(val) {
        Ok(())
    } else {
        Err(format!("[entrypoint] 非法的 {}：'{}'", name, val))
    }
}

fn valid_path(name: &str, val: &str) -> Result<(), String> {
    let re = regex::Regex::new(r"^/[A-Za-z0-9._/-]*$").expect("path regex");
    let ok = val.starts_with('/') && re.is_match(val) && !val.split('/').any(|s| s == "..");
    if ok {
        Ok(())
    } else {
        Err(format!("[entrypoint] 非法的 {}：'{}'", name, val))
    }
}

const DEFAULT_TRUSTED_PROXY_CIDRS: [&str; 6] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fc00::/7",
];

/// 解析一条 IP 或 CIDR 并归一化为 `ip/prefix`；非法值返回 None。
fn normalize_cidr(item: &str) -> Option<String> {
    let item = item.trim();
    let (net, bits) = match item.split_once('/') {
        Some((n, b)) => (n, Some(b.parse::<u8>().ok()?)),
        None => (item, None),
    };
    let addr: std::net::IpAddr = net.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    let prefix = bits.unwrap_or(max);
    if prefix > max {
        return None;
    }
    Some(format!("{}/{}", addr, prefix))
}

/// 内层 nginx 只采信 TRUSTED_PROXY_CIDRS 来源的 X-Forwarded-Proto。
/// 与 deploy/entrypoint.sh 的 trusted_proxy_geo 保持同一语义（默认回环/私网）。
fn trusted_proxy_geo(raw: &str) -> Result<String, String> {
    let mut items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() {
        items = DEFAULT_TRUSTED_PROXY_CIDRS
            .iter()
            .map(|s| s.to_string())
            .collect();
    }
    let mut lines = Vec::new();
    let mut trust_any = false;
    for item in &items {
        let Some(net) = normalize_cidr(item) else {
            return Err(format!(
                "[entrypoint] 非法的 TRUSTED_PROXY_CIDRS 条目：'{}'（需为 IP 或 CIDR）",
                item
            ));
        };
        if net.ends_with("/0") {
            trust_any = true;
            continue;
        }
        lines.push(format!("    {} 1;", net));
    }
    if trust_any {
        lines = vec!["    0.0.0.0/0 1;".to_string(), "    ::/0 1;".to_string()];
    }
    Ok(lines.join("\n"))
}

/// 渲染容器内置 nginx 配置（对应 entrypoint.sh 里的 python 片段）。
pub fn render_nginx(template: Option<&str>, out: Option<&str>) -> Result<(), String> {
    let template_path = template
        .map(|s| s.to_string())
        .unwrap_or_else(|| "/app/deploy/nginx.conf.template".to_string());
    let out_path = out
        .map(|s| s.to_string())
        .unwrap_or_else(|| "/tmp/rustdesk-api/nginx.d/default.conf".to_string());
    let get = |name: &str, default: &str| -> String {
        std::env::var(name)
            .unwrap_or_else(|_| default.to_string())
            .trim()
            .to_string()
    };
    let app_port = get("PORT", "21114");
    let api_port = get("API_PORT", "21115");
    let webroot = get("WEBROOT", "/app/webroot");
    let hbbs = get("HBBS_WS", "127.0.0.1:21118");
    let hbbr = get("HBBR_WS", "127.0.0.1:21119");
    valid_port("PORT", &app_port)?;
    valid_port("API_PORT", &api_port)?;
    valid_path("WEBROOT", &webroot)?;
    valid_hostport("HBBS_WS", &hbbs)?;
    valid_hostport("HBBR_WS", &hbbr)?;
    let behind_proxy = matches!(
        std::env::var("BEHIND_PROXY")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    );
    let template = std::fs::read_to_string(&template_path)
        .map_err(|e| format!("[entrypoint] 读取 nginx 模板 {} 失败：{}", template_path, e))?;
    let xff = if behind_proxy {
        "$proxy_add_x_forwarded_for"
    } else {
        "$remote_addr"
    };
    let proto = if behind_proxy {
        "$rd_outer_proto"
    } else {
        "$scheme"
    };
    let trusted_geo = trusted_proxy_geo(&get("TRUSTED_PROXY_CIDRS", ""))?;
    let rendered = template
        .replace("__APP_PORT__", &app_port)
        .replace("__API_PORT__", &api_port)
        .replace("__WEBROOT__", &webroot)
        .replace("__HBBS_WS__", &hbbs)
        .replace("__HBBR_WS__", &hbbr)
        .replace("__XFF_VALUE__", xff)
        .replace("__TRUSTED_PROXY_GEO__", &trusted_geo)
        .replace("__PROTO_DEFAULT__", proto);
    if let Some(parent) = Path::new(&out_path).parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("[entrypoint] 创建目录 {} 失败：{}", parent.display(), e))?;
    }
    std::fs::write(&out_path, rendered)
        .map_err(|e| format!("[entrypoint] 写入 nginx 配置 {} 失败：{}", out_path, e))?;
    Ok(())
}

/// 命令行子命令分发；返回 Some(退出码) 表示执行了子命令而不是启动服务。
pub fn cli_dispatch(args: &[String]) -> Option<i32> {
    match args.first().map(|s| s.as_str()) {
        Some("--version") | Some("-V") => {
            println!("rustdesk-api {}", config::APP_VERSION);
            Some(0)
        }
        Some("render-nginx") => match render_nginx(
            args.get(1).map(|s| s.as_str()),
            args.get(2).map(|s| s.as_str()),
        ) {
            Ok(()) => Some(0),
            Err(e) => {
                eprintln!("{}", e);
                Some(1)
            }
        },
        Some("install-web") => {
            let mut webroot: Option<String> = None;
            let mut pkg: Option<String> = None;
            let mut force = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--webroot" => {
                        webroot = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--pkg" => {
                        pkg = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--force" => {
                        force = true;
                        i += 1;
                    }
                    other => {
                        eprintln!("install-web: 未知参数 {}", other);
                        return Some(2);
                    }
                }
            }
            let (Some(webroot), Some(pkg)) = (webroot, pkg) else {
                eprintln!("用法: rustdesk-api install-web --webroot DIR --pkg FILE [--force]");
                return Some(2);
            };
            match install_web_package(Path::new(&pkg), Path::new(&webroot), force) {
                Ok(_) => Some(0),
                Err(e) => {
                    eprintln!("[entrypoint] {}", e);
                    Some(1)
                }
            }
        }
        Some("migrate-legacy") => Some(crate::migrate::cli(&args[1..])),
        Some("rotate-secrets") => Some(crate::rotate::cli(&args[1..])),
        Some("cleanup-expired") => {
            // 一次性清理：按当前环境（DATA_DIR）打开数据库并删除过期 OIDC 记录。
            let cfg = match config::Config::load() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{}", e);
                    return Some(1);
                }
            };
            match crate::db::init_pool(&cfg.db_path) {
                Ok(pool) => {
                    let cleaned = crate::api_oidc::run_cleanup(&pool);
                    println!("cleaned {} expired OIDC login record(s)", cleaned);
                    Some(0)
                }
                Err(e) => {
                    eprintln!("{}", e);
                    Some(1)
                }
            }
        }
        Some(other) if other.starts_with('-') => {
            eprintln!("unknown option: {}", other);
            Some(2)
        }
        _ => None,
    }
}

/// 供单元测试使用：把 tar.gz 解压到临时目录（复用生产代码路径）。
#[cfg(test)]
pub(crate) fn extract_for_test(pkg: &Path, dest: &Path) -> Result<(), String> {
    extract_tar_gz(pkg, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_urlsafe_matches_python_shape() {
        // Python: len(secrets.token_urlsafe(50)) == 67, len(token_urlsafe(32)) == 43
        assert_eq!(crypto::token_urlsafe(50).len(), 67);
        assert_eq!(crypto::token_urlsafe(32).len(), 43);
        assert!(!crypto::token_urlsafe(32).contains('='));
    }

    #[test]
    fn safe_entry_path_rejects_escape() {
        assert_eq!(safe_entry_path(b"a/b.txt"), Some(PathBuf::from("a/b.txt")));
        assert_eq!(
            safe_entry_path(b"./a/b.txt"),
            Some(PathBuf::from("a/b.txt"))
        );
        assert_eq!(safe_entry_path(b"../a"), None);
        assert_eq!(safe_entry_path(b"a/../../b"), None);
        assert_eq!(safe_entry_path(b"/etc/passwd"), None);
        assert_eq!(safe_entry_path(b"C:\\Windows\\x"), None);
        assert_eq!(safe_entry_path(b""), None);
    }

    fn tar_gz(entries: &[(&str, &[u8], tar::EntryType)]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (path, data, kind) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                // tar::Builder 自己会拒绝含 .. 的路径；这里直接写 name 字段来构造恶意包。
                {
                    let bytes = header.as_mut_bytes();
                    bytes[..100].fill(0);
                    bytes[345..500].fill(0);
                    let name = path.as_bytes();
                    bytes[..name.len()].copy_from_slice(name);
                }
                header.set_cksum();
                builder.append(&header, std::io::Cursor::new(data)).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    #[test]
    fn archive_extracts_regular_files_and_rejects_unsafe_entries() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // 测试环境的 TEMP 可能不可写，落在 crate 自己的 target 目录下。
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("standalone-test-{}-{}", std::process::id(), stamp));
        std::fs::create_dir_all(&dir).unwrap();
        let pkg = dir.join("good.tar.gz");
        std::fs::write(
            &pkg,
            tar_gz(&[("web/index.html", b"hi", tar::EntryType::Regular)]),
        )
        .unwrap();
        let dest = dir.join("out");
        extract_for_test(&pkg, &dest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("web").join("index.html")).unwrap(),
            "hi"
        );

        // 上级目录 / 绝对路径：第三方预构建包里的越界条目必须整包拒绝。
        for bad in ["../evil.txt", "web/../../evil.txt", "/etc/evil.txt"] {
            let pkg = dir.join("bad.tar.gz");
            std::fs::write(&pkg, tar_gz(&[(bad, b"x", tar::EntryType::Regular)])).unwrap();
            let err = extract_for_test(&pkg, &dir.join("bad-out")).unwrap_err();
            assert!(err.contains("不安全的归档路径"), "{}", err);
            assert!(!dir.join("evil.txt").exists());
            assert!(!Path::new("/etc/evil.txt").exists());
        }

        // 符号链接同样拒绝（预构建包只允许普通文件与目录）。
        let pkg = dir.join("link.tar.gz");
        std::fs::write(&pkg, tar_gz(&[("web/link", b"", tar::EntryType::Symlink)])).unwrap();
        let err = extract_for_test(&pkg, &dir.join("link-out")).unwrap_err();
        assert!(err.contains("不安全的归档条目"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_list_contains_loopback() {
        let hosts = default_allowed_hosts();
        let parts: Vec<&str> = hosts.split(',').collect();
        assert!(parts.contains(&"127.0.0.1"));
        assert!(parts.contains(&"localhost"));
        assert!(parts.contains(&"[::1]"));
    }

    #[test]
    fn port_validation_messages() {
        assert!(valid_port("PORT", "21114").is_ok());
        assert!(valid_port("PORT", "0").is_err());
        assert!(valid_port("PORT", "65536").is_err());
        assert!(valid_port("PORT", "abc").is_err());
        assert!(valid_hostport("HBBS_WS", "127.0.0.1:21118").is_ok());
        assert!(valid_hostport("HBBS_WS", "[::1]:21118").is_ok());
        assert!(valid_hostport("HBBS_WS", "bad host").is_err());
        assert!(valid_path("WEBROOT", "/app/webroot").is_ok());
        assert!(valid_path("WEBROOT", "/app/../etc").is_err());
        assert!(valid_path("WEBROOT", "relative").is_err());
    }
    #[test]
    fn trusted_proxy_geo_follows_config() {
        let def = trusted_proxy_geo("").unwrap();
        assert!(def.contains("127.0.0.0/8 1;"), "{}", def);
        assert!(def.contains("10.0.0.0/8 1;"), "{}", def);
        assert!(!def.contains("/0 1;"), "{}", def);
        // 跨机反向代理：填它的地址即可被内层 nginx 采信 X-Forwarded-Proto。
        let ext = trusted_proxy_geo("203.0.113.7, 10.1.0.0/16").unwrap();
        assert!(ext.contains("203.0.113.7/32 1;"), "{}", ext);
        assert!(ext.contains("10.1.0.0/16 1;"), "{}", ext);
        assert!(!ext.contains("127.0.0.0/8 1;"), "{}", ext);
        // 0.0.0.0/0 视为信任所有来源（双栈都放行）。
        let any = trusted_proxy_geo("0.0.0.0/0").unwrap();
        assert!(
            any.contains("0.0.0.0/0 1;") && any.contains("::/0 1;"),
            "{}",
            any
        );
        // 非法条目必须拒绝，避免把任意文本注入 nginx 配置。
        assert!(trusted_proxy_geo("not-an-ip").is_err());
        assert!(trusted_proxy_geo("10.0.0.0/33").is_err());
        assert!(trusted_proxy_geo("1.2.3.4; }").is_err());
    }
}
