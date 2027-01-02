"""独立运行入口（PyInstaller 打包版）。

双击或直接执行生成的 rustdesk-api-server 可执行文件即可启动：
- 数据（SQLite、录像、日志）保存在可执行文件旁的 data/ 目录；
- 首次运行自动生成并保存 SECRET_KEY / SECRET_ENCRYPTION_KEY 到可执行文件旁的 secrets/；
- 默认监听 0.0.0.0:21114，可用 PORT 环境变量覆盖；
- 可选的 .env 放在可执行文件旁（DATA_DIR 也可指向别处）。
"""

from __future__ import annotations

import hashlib
import logging
import os
import secrets
import shutil
import sys
import tarfile
import threading
import time
from pathlib import Path

logger = logging.getLogger(__name__)


def _lan_ip() -> str | None:
    import socket

    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect(("8.8.8.8", 80))
            ip = sock.getsockname()[0]
        return None if ip.startswith("127.") else ip
    except OSError:
        return None


def _has_desktop() -> bool:
    if not sys.platform.startswith("linux"):
        return True
    return bool(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"))


def _default_allowed_hosts() -> str:
    """独立包默认只接受本机、探测到的局域网 IP 与本机主机名，避免任意 Host 被反射。"""
    import socket

    hosts = ["127.0.0.1", "localhost", "[::1]"]
    lan_ip = _lan_ip()
    if lan_ip:
        hosts.append(lan_ip)
        if ":" in lan_ip:
            hosts.append(f"[{lan_ip}]")
    try:
        hostname = socket.gethostname().strip()
    except OSError:
        hostname = ""
    if hostname:
        hosts.extend([hostname, f"{hostname}.local"])
    return ",".join(dict.fromkeys(hosts))


def _read_or_create_secret(path: Path, factory) -> str:
    """原子创建 0600 密钥文件；并发首启时只接受先写入磁盘的那一份。"""
    for _attempt in range(3):
        try:
            existing = path.read_text(encoding="utf-8").strip()
            if existing:
                return existing
        except OSError:
            pass
        value = factory()
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            continue
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(value + "\n")
        return value
    raise SystemExit(f"[rustdesk-api] 无法读取或创建密钥文件 {path}，请检查数据目录权限。")


def _move_legacy_secret(old: Path, new: Path) -> None:
    """把旧版 data/secret_key 移出备份目录，保留原值以免已有会话与密文失效。"""
    if not old.exists():
        return
    if new.exists():
        # 新密钥已生效时旧文件只是残留；删除它，避免继续随 data/ 备份泄露。
        old.unlink(missing_ok=True)
        return
    try:
        os.replace(old, new)
    except OSError:
        # 跨文件系统时才需要复制；先写新文件再删旧文件，避免中途丢失唯一副本。
        new.write_text(old.read_text(encoding="utf-8"), encoding="utf-8")
        try:
            new.chmod(0o600)
        except OSError:
            pass
        old.unlink(missing_ok=True)


def _app_home() -> Path:
    if getattr(sys, "frozen", False):
        return Path(sys.executable).resolve().parent
    return Path(__file__).resolve().parent.parent


def _bundle_root(home: Path) -> Path:
    """PyInstaller onedir 把 datas 放在 _internal，源码运行时就在仓库目录。"""
    return Path(getattr(sys, "_MEIPASS", home))


def _ensure_webclient(home: Path, data_dir: Path) -> Path:
    """首次运行时把镜像内置的网页远控包解压到 data/webroot/web。"""
    web_root = data_dir / "webroot" / "web"
    if (web_root / "index.html").exists():
        return web_root
    packages = sorted((_bundle_root(home) / "deploy" / "web").glob("rustdesk-web-*.tar.gz"))
    if not packages:
        return web_root
    web_root.parent.mkdir(parents=True, exist_ok=True)
    staging = web_root.parent / ".web.new"
    shutil.rmtree(staging, ignore_errors=True)
    staging.mkdir(parents=True)
    try:
        checksum = packages[-1].with_name(packages[-1].name + ".sha256")
        if not checksum.exists():
            raise ValueError("Web 客户端安装包缺少 SHA-256 校验文件")
        expected = checksum.read_text(encoding="ascii").split()[0].lower()
        actual = hashlib.sha256(packages[-1].read_bytes()).hexdigest()
        if actual != expected:
            raise ValueError("Web 客户端安装包 SHA-256 校验失败")
        with tarfile.open(packages[-1], "r:gz") as archive:
            try:
                archive.extractall(staging, filter="data")  # Python 3.12+
            except TypeError:
                base = staging.resolve()
                for member in archive.getmembers():
                    if member.issym() or member.islnk() or member.isdev():
                        raise ValueError(f"不安全的归档条目：{member.name}")
                    target = (base / member.name).resolve()
                    if base != target and base not in target.parents:
                        raise ValueError(f"不安全的归档路径：{member.name}")
                archive.extractall(staging)
        if web_root.exists():
            shutil.rmtree(web_root)
        staging.rename(web_root)
        print(f"[rustdesk-api] 已安装网页远控到 {web_root}", flush=True)
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    return web_root


def _read_old_keys(path: Path) -> list[str]:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return []
    return [line.strip() for line in text.splitlines() if line.strip()]


def _append_old_key(path: Path, key: str) -> None:
    if key in _read_old_keys(path):
        return
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a", encoding="utf-8") as handle:
            handle.write(key + "\n")
    except OSError as exc:
        logger.warning("failed to persist encryption old key: %s", exc)


def _prepare_environment(home: Path) -> Path:
    # 目录、密钥与库文件仅属主可读写（数据库含会话密钥，secrets 含主密钥）。
    os.umask(0o077)
    # 先读可执行文件旁的 .env，允许其中覆盖 DATA_DIR / PORT / ALLOWED_HOSTS。
    try:
        from rustdesk_server_api.env import load_env_file

        load_env_file(home / ".env")
    except Exception:
        pass

    data_dir = Path(os.environ.get("DATA_DIR") or home / "data").resolve()
    secrets_dir = Path(os.environ.get("SECRETS_DIR") or home / "secrets").resolve()
    try:
        data_dir.mkdir(parents=True, exist_ok=True)
        secrets_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        try:
            secrets_dir.chmod(0o700)
        except OSError:
            pass
        for sub in ("db", "records", "logs"):
            (data_dir / sub).mkdir(parents=True, exist_ok=True)
            try:
                (data_dir / sub).chmod(0o700)
            except OSError:
                pass
        try:
            data_dir.chmod(0o700)
        except OSError:
            pass
    except OSError as exc:
        raise SystemExit(
            f"[rustdesk-api] 无法创建数据目录 {data_dir} 或密钥目录 {secrets_dir}：{exc}\n"
            "请检查路径是否存在、是否有写权限，或通过 DATA_DIR / SECRETS_DIR 指定其他目录。"
        ) from exc

    # 打包版要让数据库、日志落到可执行文件旁，而不是临时解包目录。
    os.environ["DATA_DIR"] = str(data_dir)
    os.environ.setdefault("WEBCLIENT_ROOT", str(_ensure_webclient(home, data_dir)))

    # 独立运行时默认允许本机与探测到的局域网地址；可用 .env 覆盖为具体域名。
    os.environ.setdefault("ALLOWED_HOSTS", _default_allowed_hosts())

    key_file = secrets_dir / "secret_key"
    _move_legacy_secret(data_dir / "secret_key", key_file)
    if not os.environ.get("SECRET_KEY"):
        key = _read_or_create_secret(key_file, lambda: secrets.token_urlsafe(50))
        os.environ["SECRET_KEY"] = key

    old_keys_file = secrets_dir / "encryption_old_keys"
    if not os.environ.get("SECRET_ENCRYPTION_KEY"):
        encryption_file = secrets_dir / "encryption_key"
        encryption_existed = encryption_file.exists()
        encryption_key = _read_or_create_secret(encryption_file, lambda: secrets.token_urlsafe(50))
        os.environ["SECRET_ENCRYPTION_KEY"] = encryption_key
        if not encryption_existed:
            # 旧版未单独配置加密密钥时由 SECRET_KEY 派生；把旧值写入轮换列表并落盘，
            # 否则升级后的下一次重启会丢失旧密钥，已有的 v2 密文无法解密。
            previous = os.environ.get("SECRET_KEY", "")
            if previous and previous != encryption_key:
                _append_old_key(old_keys_file, previous)
    old_keys = [item.strip() for item in os.environ.get("SECRET_ENCRYPTION_OLD_KEYS", "").split(",") if item.strip()]
    for key in _read_old_keys(old_keys_file):
        if key not in old_keys:
            old_keys.append(key)
    current_key = os.environ.get("SECRET_ENCRYPTION_KEY", "")
    old_keys = [key for key in old_keys if key and key != current_key]
    if old_keys:
        os.environ["SECRET_ENCRYPTION_OLD_KEYS"] = ",".join(old_keys)

    # 首次初始化需要部署密钥，避免同一局域网内他人抢先创建管理员。
    if not os.environ.get("WEB_SETUP_TOKEN"):
        token_file = data_dir / "setup_token"
        token = _read_or_create_secret(token_file, lambda: secrets.token_urlsafe(32))
        os.environ["WEB_SETUP_TOKEN"] = token

    return home


def main() -> int:
    # 英文 Windows 控制台默认 cp1252，必须在任何中文输出（含 _ensure_webclient）之前切换为 UTF-8。
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            try:
                stream.reconfigure(encoding="utf-8", errors="replace")
            except Exception:
                pass

    home = _app_home()
    if not getattr(sys, "frozen", False):
        sys.path.insert(0, str(home))
    home = _prepare_environment(home)
    os.environ.setdefault("DJANGO_SETTINGS_MODULE", "rustdesk_server_api.settings")

    import django

    django.setup()

    from django.core.management import call_command

    call_command("migrate", interactive=False, verbosity=0)
    # db 缓存后端需要 rustdesk_cache 表；Docker 镜像由 entrypoint.sh 建，裸机包在这里建。
    call_command("createcachetable", verbosity=0)

    # 独立包没有外部 cron：用守护线程定期清理过期 OIDC 记录。
    try:
        cleanup_interval = int(os.environ.get("CLEANUP_INTERVAL_SECONDS", "3600"))
    except ValueError:
        cleanup_interval = 3600
    if cleanup_interval > 0:
        call_command("cleanup_expired_logins", verbosity=0)

        def _cleanup_loop() -> None:
            while True:
                time.sleep(cleanup_interval)
                try:
                    call_command("cleanup_expired_logins", verbosity=0)
                except Exception:
                    logger.exception("OIDC cleanup failed")

        threading.Thread(target=_cleanup_loop, name="oidc-cleanup", daemon=True).start()

    try:
        from waitress import serve

        from rustdesk_server_api.wsgi import application

        host = os.environ.get("HOST", "0.0.0.0")
        port = int(os.environ.get("PORT", "21114"))
        threads = int(os.environ.get("WEB_THREADS", "8"))
        console_url = f"http://127.0.0.1:{port}/console/"
        lan_ip = _lan_ip()
        lan_url = f"http://{lan_ip}:{port}/console/" if lan_ip else ""
        lines = [
            "",
            "=" * 64,
            "  RustDesk API Server 已启动",
            f"  控制台（本机）：  {console_url}",
            f"  网页远控：        http://127.0.0.1:{port}/web/  （需先登录控制台）",
        ]
        if lan_url:
            lines.append(f"  控制台（局域网）：{lan_url}")
        try:
            from django.apps import apps

            needs_setup = not apps.get_model("api", "UserProfile").objects.exists()
        except Exception:
            needs_setup = False
        if not needs_setup:
            # 初始化完成后不再保留部署密钥文件，也不把旧密钥继续留在环境里。
            try:
                (Path(os.environ["DATA_DIR"]) / "setup_token").unlink(missing_ok=True)
            except OSError:
                pass
            os.environ.pop("WEB_SETUP_TOKEN", None)
        if needs_setup:
            # 只显示密钥文件位置，不把部署密钥打到终端/日志里。
            lines.append(
                f"  初始化密钥文件：  {Path(os.environ['DATA_DIR']) / 'setup_token'}（首次创建管理员时使用，勿外传）"
            )
        lines += [
            f"  健康检查：        http://127.0.0.1:{port}/api/health",
            f"  数据目录：        {os.environ['DATA_DIR']}",
            "  按 Ctrl+C 停止服务",
            "=" * 64,
            "",
        ]
        print("\n".join(lines), flush=True)

        if os.environ.get("OPEN_BROWSER", "1").lower() not in ("0", "false", "no", "off"):
            if _has_desktop():
                import webbrowser

                def _open_console() -> None:
                    try:
                        webbrowser.open(console_url)
                    except Exception:
                        pass

                threading.Timer(1.5, _open_console).start()
            else:
                print("[rustdesk-api] 未检测到桌面环境，请手动用浏览器打开上面的控制台地址。", flush=True)

        serve(application, host=host, port=port, threads=threads)
    except KeyboardInterrupt:
        print("\n[rustdesk-api] 已停止")
    except OSError as exc:
        print(f"[rustdesk-api] 启动失败：端口 {os.environ.get('PORT', '21114')} 可能已被占用（{exc}）", file=sys.stderr)
        return 1
    except Exception as exc:  # pragma: no cover - 仅在打包版运行时触发
        print(f"[rustdesk-api] 启动失败：{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
