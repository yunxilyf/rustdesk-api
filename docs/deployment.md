# 生产部署指南

面向商业化部署的最小可用方案：单机 + WSGI + 反向代理，或直接容器化。
文中命令以 Linux 为例，Windows 差异单独标注。

## 1. 组件与端口

| 组件 | 说明 |
|---|---|
| Django 应用 | API（`/api/*`）、TDesign 控制台（`/console/`）、网页远控（`/web/`）、Django Admin（`/admin/`） |
| 数据库 | 默认 SQLite（自动 WAL）；生产推荐 Postgres，其次 MySQL |
| 缓存 | 默认数据库缓存（`rustdesk_cache` 表）；多进程部署天然共享，`CACHE_BACKEND=locmem` 可切回进程内，也可用 Redis |
| 历史录像目录 | 默认 `records/`，可用 `RECORD_ROOT` 指定 |
| 端口 | 默认 `21114`（RustDesk API 默认端口），建议由 nginx 暴露 443 |

将客户端的 `api-server` 配为客户端所在网络可达的 HTTPS 地址，例如 `https://rd.example.com`。

## 2. 安装

```bash
cd /opt/rustdesk-api
python3 -m venv .venv
. .venv/bin/activate
pip install -r requirements.txt
pip install -r requirements-prod.txt      # gunicorn + redis 等生产依赖
```

Windows：

```powershell
py -3 -m venv .venv
.\.venv\Scripts\activate
pip install -r requirements.txt
pip install -r requirements-prod.txt      # 会装 waitress
```

## 2.1 免安装可执行包（Linux / Windows）

GitHub Releases 提供 PyInstaller 免安装包（目录形式，内含可执行文件与运行库），无需 Python、Docker 或数据库：

| 平台 | 文件 | 运行 |
| --- | --- | --- |
| Linux x86_64 | `rustdesk-api-server-<版本>-linux-x86_64.tar.gz` | `tar -xzf ... && cd rustdesk-api-server && ./rustdesk-api-server` |
| Windows x64 | `rustdesk-api-server-<版本>-windows-x64.zip` | 解压后进入目录，双击 `rustdesk-api-server.exe` |

- 数据目录：可执行文件旁的 `data/`（`db/db.sqlite3`、`records/`、`logs/`），可用 `DATA_DIR` 覆盖。
- 密钥目录：可执行文件旁的 `secrets/`（`secret_key`、`encryption_key`，权限 0700/0600），可用 `SECRETS_DIR` 覆盖；与 `data/` 分开存放，避免随数据备份一起流出。
- 首次启动自动生成 `secrets/secret_key` 与 `secrets/encryption_key`；旧版 `data/secret_key` 会迁移到 `secrets/`。默认监听 `0.0.0.0:21114`，可用 `PORT` 覆盖。
- 默认只允许本机、启动时探测到的局域网 IP 与本机主机名；对外提供服务时在 `.env` 的 `ALLOWED_HOSTS` 中显式填写域名或公网 IP，修改配置参考[配置](#3-配置)。
- 升级：替换可执行文件，保留 `data/` 与 `secrets/`，启动时自动迁移。
- 构建：打 `v*` tag 触发 `.github/workflows/standalone.yml`；也可在 Actions 页面手动运行。

## 2.2 Rust 后端（可选）

`rust/` 提供一份与 Python 版**接口、业务表结构、前端与配置兼容**的 Rust 实现（axum 0.8 + tokio + rusqlite），可替换 Django/gunicorn 进程，客户端与控制台无需任何改动。两侧共用同一个 `DATA_DIR/db/db.sqlite3`、`.env` 与 `static/console/`（`secrets/` 只有带 `--features standalone` 的独立包会读写），可以原地切换。

**从源码构建与运行**

```bash
npm --prefix frontend ci && npm --prefix frontend run build   # 生成 static/console/
cd rust
cargo build --release --locked
cd ..
SECRET_KEY=<随机长串> STATIC_ROOT=static DATA_DIR=/var/lib/rustdesk-api ./rust/target/release/rustdesk-api
```

- 默认监听 `127.0.0.1:21114`，用 `BIND_ADDR` 覆盖（如 `0.0.0.0:21114`）；前置 nginx 的反向代理配置与第 6 节相同（`/api/*`、`/console/*`、`/web/*`、`/static/*`）；`/ws/*` 由容器内置 nginx（或 `deploy/nginx-webclient.conf.example`）转发到 hbbs/hbbr 的 21118/21119，应用本身没有 `/ws` 路由。
- 程序以**启动目录**为基准（`base_dir = current_dir()`）读取 `.env` 与默认静态目录：请在仓库根启动，或把 `.env` 放到启动目录，同时会读取 `DATA_DIR` 下的 `.env`（已存在的系统环境变量优先）。源码直跑必须由环境或 `.env` 提供 `SECRET_KEY`，`secrets/` 目录只有独立包会读取/生成。环境变量含义与第 3 节一致，仅 Rust 后端使用的变量见第 3 节末尾。
- 空库（不存在、0 字节或无业务表）会自动执行内置 `rust/schema_v1.sql` 建表（19 张 `api_*` 业务表 + `rustdesk_cache` + `rustdesk_session`，不含 Django 遗留表）；已有 Python 迁移过的库直接使用，不修改表结构。
- 从 Python 版迁移：先在停服状态运行一次 `rustdesk-api migrate-legacy`（见下），把控制台会话迁到 `rustdesk_session` 并清掉遗留表。

**从 Python 版迁移（一次性）**

```bash
rustdesk-api migrate-legacy            # 默认用 DATA_DIR/db/db.sqlite3
rustdesk-api migrate-legacy --dry-run  # 只看会删哪些表、有多少会话，不改库
```

该子命令先 `VACUUM INTO` 备份数据库（`db.sqlite3.bak-YYYYmmdd-HHMMSS`），再把 `django_session` 里未过期的控制台会话迁到 `rustdesk_session`，最后删除 `django_session`、`django_migrations`、`django_admin_log`、`django_content_type`、`auth_*`、`api_userprofile_groups`、`api_userprofile_user_permissions` 等遗留表（`rustdesk_cache` 保留：Rust 版默认缓存后端就是这张表，与 Django DatabaseCache 同结构同格式，切换后限流计数与设置缓存直接沿用）。可选参数：`--db PATH`、`--dry-run`、`--no-backup`、`--keep-sessions`。迁移后控制台会话继续有效（首次响应会自动对齐 `csrftoken` Cookie），无需重新登录；若跳过迁移直接启动，日志会提示存在遗留表，但服务正常运行。

**独立运行包**

`python rust/deploy/package.py`（先装好 Rust 工具链；加 `--skip-build` 可复用已有二进制）在 `rust/dist/` 生成：

| 平台 | 文件 | 运行 |
| --- | --- | --- |
| Linux x86_64 | `rustdesk-api-server-<版本>-linux-x86_64-rust.tar.gz` | 解压后 `./rustdesk-api-server` |
| Windows x64 | `rustdesk-api-server-<版本>-windows-x64-rust.zip` | 解压后运行 `rustdesk-api-server.exe` |

与 PyInstaller 包同构：可执行文件旁的 `data/`（`db/`、`records/`、`logs/`、`webroot/`）、`secrets/`，首次启动生成密钥、解压内置网页远控并给出初始化密钥文件位置（`data/setup_token`，不打印明文），默认 `0.0.0.0:21114`（`HOST`/`PORT` 覆盖），支持 `install-web` 与 `render-nginx` 子命令。升级时替换可执行文件并保留 `data/` 与 `secrets/`。

**容器镜像**

```bash
docker build -f rust/Dockerfile -t rustdesk-api:rust .
```

三阶段构建（Node 构建控制台 → Rust release 编译 → Debian 运行时），入口 `rust/deploy/entrypoint.sh` 与 Python 镜像同构：单端口 `21114`（内置 nginx）、`WEBCLIENT_AUTO_INSTALL`、`RUN_MIGRATIONS`、`CLEANUP_INTERVAL_SECONDS` 等变量语义一致。Rust 预构建镜像推送到 GHCR 的 `-rust` 后缀标签（`ghcr.io/yunxilyf/rustdesk-api:latest-rust`、`2.0.0-rust` 等），与 Python 镜像的 `latest` 互不覆盖，由 `.github/workflows/docker-rust.yml` 构建冒烟后推送（目前仅 `linux/amd64`，arm64 需本地 `docker buildx` 自行构建）；独立包（`-rust` 后缀，linux-x86_64 与 windows-x64）由 `.github/workflows/standalone-rust.yml` 构建并上传到 Release。

**与 Python 版的差异（切换前须知）**

| 项目 | 说明 |
| --- | --- |
| 控制台会话 | 存于 `rustdesk_session` 表（带密码指纹，改密/重置密码即失效）；运行 `migrate-legacy` 后原会话继续可用，否则需重新登录一次 |
| 数据库 | 仅 SQLite（WAL）；`DATABASE_TYPE`、`DB_*` 不生效；`CACHE_BACKEND` 支持 `db`（默认）与 `locmem` |
| 限流/缓存 | 默认与 Python 共用 `rustdesk_cache` 表（键 `:1:<raw>`、值 `base64(pickle)`，两侧互通，切实现不清零限流计数）；`CACHE_BACKEND=locmem` 改为进程内缓存。不支持 Redis（`CACHE_URL=redis://` 时启动直接报错） |
| 健康检查 | `/api/health` 的 `cache_backend` 为实际后端（`db` / `locmem`），默认与 Python 一致 |
| Django Admin | Rust 版不提供 `/admin` 后台（只 302 到控制台）；设备 UUID 重登记的「允许所选设备重新登记」「确认待确认身份」两个后台动作只在 Python 版可用，Rust 版需由管理员带 Bearer 调客户端接口完成，或临时切回 Python 版操作 |
| 列表接口 | 控制台列表（用户、设备、地址簿/联系人/标签、分组、连接/文件日志）的过滤、计数与分页已在 SQL 侧下推，结果与 Python 一致（见 rust_rewrite_plan.md §16.3） |

完整实现说明与逐项差异见 [rust_rewrite_plan.md](rust_rewrite_plan.md)。

## 3. 配置

复制模板并修改：

```bash
cp .env.example .env
python -c "import secrets;print('SECRET_KEY='+secrets.token_urlsafe(50))"
```

应用启动时会自动读取项目根目录的 `.env`（已存在的系统环境变量优先）。
常用变量见 `.env.example`（容器/独立包还会读取 `PORT`、`HOST`、`DATA_DIR`、`WEBROOT`、`WEB_CONCURRENCY`、`WEB_THREADS`、`RUN_MIGRATIONS`、`WEBCLIENT_AUTO_INSTALL`、`HBBS_WS`、`HBBR_WS` 等，见正文与 `deploy/README-STANDALONE.md`）：

| 变量 | 生产建议 | 说明 |
|---|---|---|
| `DEBUG` | `0` | 关闭调试，避免泄露堆栈 |
| `SECRET_KEY` | 至少 50 个随机字符 | `DEBUG=0` 时启动必填，缺失或使用旧默认值会直接拒绝启动 |
| `SECRET_ENCRYPTION_KEY` | 独立随机长串 | 可选：加密数据库中的 OAuth/OIDC 客户端密钥、OIDC 令牌等敏感字段；不填由 `SECRET_KEY` 派生。首次设置后不要随意更换 |
| `SECRET_ENCRYPTION_OLD_KEYS` | 轮换期间临时填写 | 可选：逗号分隔的旧加密主密钥。密钥轮换时保留旧值直到旧密文全部迁移，轮换完成后移除；旧值仍可解密但不会用于新密文。写入新密钥后执行一次 `rotate_secrets`（Rust：`rotate-secrets`）把旧密文重写为当前主密钥下的 v2 密文 |
| `SECRETS_DIR` | `./secrets` | 仅免安装包/源码直跑：保存 `secret_key`、`encryption_key`；应与 `DATA_DIR` 分离 |
| `ALLOWED_HOSTS` | `rd.example.com,127.0.0.1` | 允许的域名与本机健康探测地址 |
| `CSRF_TRUSTED_ORIGINS` | `https://rd.example.com` | 控制台/后台的来源 |
| `HTTPS` | `1` | 开启 Secure Cookie、HSTS、SSL 跳转 |
| `BEHIND_PROXY` | `1` | 信任外层 nginx 的 `X-Forwarded-Proto`；只有直连地址属于 `TRUSTED_PROXY_CIDRS` 时才采信 `X-Forwarded-For` |
| `TRUSTED_PROXY_CIDRS` | 留空（默认本机/私网） | 可选：允许提供 `X-Forwarded-For`/`X-Forwarded-Proto` 的反向代理网段，逗号分隔 IP 或 CIDR；同时决定容器内置 nginx 采信哪个外层来源的 `X-Forwarded-Proto`。反向代理在另一台服务器或云负载均衡上时，必须把它的地址（或网段）加进来，否则 HTTPS 站会反复 301；公网直连时不要扩大此范围 |
| `TRUSTED_PROXY_COUNT` | 留空 | 可选：多层代理（如 CDN + nginx）时显式指定可信代理跳数；留空自动推导 |
| `ID_SERVER` | 留空或域名 | 网页远控信令服务器；Docker 内置 nginx 下留空自动按请求地址推导（纯 IP/非默认端口走同源 `ws(s)://<host>/ws/id`） |
| `RELAY_SERVER` | 留空 | 网页远控中继服务器；通常留空由 hbbs 下发 |
| `API_SERVER` | 留空 | 网页远控调用的 API 地址；留空默认当前访问地址 |
| `RUSTDESK_KEY` | hbbs 公钥 | `id_ed25519.pub` 内容，网页远控连接必填 |
| `WEBCLIENT_ROOT` | `/app/webroot/web` | 免安装包 / 直连模式由 Django 提供 `/web/` 时的静态目录；Docker 内置 nginx 使用 `WEBROOT` |
| `WEBCLIENT_AUTO_INSTALL` | `1` | 容器启动时自动解压内置网页远控包到 `WEBROOT`；升级用 `WEBCLIENT_FORCE_UPDATE=1` |
| `HBBS_WS` / `HBBR_WS` | `host.docker.internal:21118/21119` | 容器内置 nginx 代理 `/ws/id` 与 `/ws/relay` 的上游地址 |
| `CACHE_URL` | `redis://127.0.0.1:6379/0` | 可选：配置后优先使用 Redis；连接初始化或运行失败时限流/缓存按安全策略降级，建议先用健康检查确认可用 |
| `CACHE_BACKEND` | `db` | 没有 Redis 时的共享缓存；Docker 入口脚本会自动建 `rustdesk_cache` 表，裸机部署请手动执行 `python manage.py createcachetable`（免安装包已内置） |
| `HEALTH_TOKEN` | 随机串 | 远端监控读取健康检查详情时带的 `X-Health-Token` |
| `ALLOW_REGISTRATION` | `0` | 关闭自助注册，由管理员建号 |
| `WEB_SETUP_TOKEN` | 留空 | 如需网页初始化，单独生成至少 32 字符的随机密钥，完成后清除 |
| `LOGIN_MAX_ATTEMPTS` | `8` | 窗口内失败次数上限 |
| `LOGIN_IP_MAX_ATTEMPTS` | `30` | 同一 IP 对登录/注册接口的总失败上限（防撞库；Redis/数据库缓存下跨进程生效） |
| `LOGIN_LOCK_SECONDS` | `300` | 锁定时长（秒） |
| `SYSTEMINFO_RATE_LIMIT` / `HEARTBEAT_RATE_LIMIT` / `AUDIT_RATE_LIMIT` | `300` / `600` / `300` | 匿名接口每 IP 每分钟上限；0 表示关闭 |
| `OIDC_CLIENT_FLOW` | `0` | 是否启用客户端轮询式第三方登录；默认关闭以免登录 state 被转发后由他人取走令牌。开启后发起、回调和轮询必须来自同一来源 IP；控制台网页第三方登录不受影响 |
| `AUTO_BIND_ON_LOGIN` | `0` | 登录时自动绑定未归属设备；默认关闭，匿名 sysinfo 可被伪造预占，建议由管理员在控制台分配 |
| `SYSINFO_ALLOW_PRESETS` | `0` | 是否允许 sysinfo 的 `preset-*` 字段改名/建共享地址簿/分组；仅对已归属且 UUID 匹配的设备生效，匿名设备即使开启也拒绝 |
| `TOKEN_TTL_SECONDS` | `2592000` | 客户端令牌有效期（30 天）；有效令牌随认证请求续期 |
| `TOKEN_ABSOLUTE_TTL_SECONDS` | `7776000` | 令牌绝对有效期（90 天，自签发起算）：滑动续期不会超过该上限，到期必须重新登录；`0` 表示不限制。同一设备重新登录会重置签发时间 |
| `SESSION_COOKIE_AGE` | `1209600` | 控制台登录会话有效期（秒，默认 14 天）；Cookie 与数据库会话同时按它计算，过期后需重新登录 |
| `REGISTER_MAX_PER_HOUR` | `10` | 每个 IP 每小时注册提交上限（开启注册时生效）；用户名/密码格式或强度校验失败不消耗额度，共享出口 IP 下可适当调高 |
| `SETUP_MAX_PER_HOUR` | `10` | 每个 IP 每小时初始化尝试上限 |
| `HEARTBEAT_TOKEN_REFRESH_SECONDS` | `86400` | 剩余不足该秒数时续期，避免频繁写库 |
| `DATABASE_TYPE` | `SQLITE`/`MYSQL`/`POSTGRES` | 连接信息用 `DB_NAME/DB_USER/DB_PASSWORD/DB_HOST/DB_PORT`（兼容旧 `MYSQL_*`） |
| `RECORD_ROOT` | `/var/lib/rustdesk-api/records` | 历史录像归档目录 |
| `LOG_DIR` | `/var/log/rustdesk-api` | 日志目录，10MB 轮转保留 5 份 |

> 仅 Rust 后端使用的变量（Python 版忽略）：`BIND_ADDR`（监听地址，默认 `127.0.0.1:21114`；独立包用 `HOST`/`PORT`，默认 `0.0.0.0:21114`）、`STATIC_ROOT`（控制台静态目录，默认 `<项目>/static`）。`CLEANUP_INTERVAL_SECONDS`（过期 OIDC 登录记录清理周期，0 关闭；独立包与容器入口默认 3600，源码直跑默认关闭）两侧都读取。`DATABASE_TYPE`、`DB_*` 在 Rust 后端不生效（仅 SQLite）；`CACHE_BACKEND` 支持 `db`（默认，与 Python 共用 `rustdesk_cache`）和 `locmem`，`CACHE_URL` 配成 Redis 时 Rust 启动报错。
>
> 数据库驱动：Docker 镜像已内置 `psycopg[binary]`，PostgreSQL 开箱即用。MySQL 需要 `mysqlclient`，
> 依赖 `default-libmysqlclient-dev`、`pkg-config`、`build-essential` 编译，当前镜像未内置；
> 用 MySQL 时请基于 `deploy/requirements-docker.txt` 自行扩展镜像。

在 `.env` 写入生成的密钥。可通过 `python manage.py check --deploy` 检查 Django 配置、通配域名和网页初始化开关。

## 4. 初始化

```bash
python manage.py migrate
python manage.py ensure_admin
npm --prefix frontend ci
npm --prefix frontend run build
python manage.py collectstatic --noinput
```

`ensure_admin` 在交互终端读取密码；非交互运行（Docker、CI）会生成随机密码并打印一次，部署者登录后应立即修改。自动化部署也可通过 `SMOKE_ADMIN_USER`、`SMOKE_ADMIN_PASSWORD` 注入专用凭据。
裸机运行时需要 Node.js 22 生成 `static/console/`。容器镜像在构建时完成这一步。

## 5. 启动

### Linux（gunicorn + systemd）

```bash
gunicorn rustdesk_server_api.wsgi:application \
  --bind 127.0.0.1:21114 --workers 4 --timeout 60 --access-logfile -
```

仓库自带 systemd 模板 `deploy/rustdesk-api.service`（`Type=notify`、`Group=rustdesk`、`EnvironmentFile=/etc/rustdesk-api.env`、`ExecStart=… gunicorn -c deploy/gunicorn.conf.py rustdesk_server_api.wsgi:application`，并带 `NoNewPrivileges`、`PrivateTmp`、`ProtectSystem=full`、`ReadWritePaths` 等加固项）。复制到 `/etc/systemd/system/`，把 `.env` 放到 `/etc/rustdesk-api.env`（`chmod 600`），然后 `systemctl daemon-reload && systemctl enable --now rustdesk-api`。

### Windows（waitress）

```powershell
.\.venv\Scripts\waitress-serve.exe --listen=127.0.0.1:21114 --threads=8 rustdesk_server_api.wsgi:application
```

长期运行建议用 NSSM 注册为服务，或使用任务计划程序开机启动；
`RECORD_ROOT`、`LOG_DIR` 指向有写权限的目录。

### Docker

容器方式见根目录 README。镜像内置 nginx，`21114` 一个端口同时提供 API、控制台、静态文件和网页远控；外部访问仍建议由宿主机 HTTPS 反向代理转发。

用本仓库 `Dockerfile` 构建的镜像已内置 nginx 和网页远控预构建包（`deploy/web/rustdesk-web-1.5.5.tar.gz`）：`entrypoint.sh` 首次启动解压到 `/app/webroot`，容器内 nginx 直接用 `21114` 提供 `/console/`、`/web/`、`/api/` 与 `/ws/*`，并通过 `auth_request /_web_auth` 校验控制台会话（共享登录、双向退出与实时断连）。宿主机只需要把 `21114` 反代到 443，不必再单独配置 `/web/` 静态站点。`HBBS_WS`/`HBBR_WS` 指向 hbbs/hbbr（compose 默认 `host.docker.internal:21118/21119`）。升级网页包时设 `WEBCLIENT_FORCE_UPDATE=1` 重启一次；详细配置见 [webclient.md](webclient.md)。

容器中的 nginx、Django 与 gunicorn 均以非 root 用户 `app`（UID/GID 10001）运行。挂载到 `/app/db`、`/app/records`、`/app/logs`、`/app/webroot` 的宿主机目录需允许 UID 10001 写入（例如 `chown -R 10001:10001 data webroot`）；如果使用外部数据库则无需挂载 `/app/db`。内置 nginx 只允许与 `Host` 同源的浏览器 WebSocket Upgrade 访问 `/ws/id` 与 `/ws/relay`，并对每 IP 的 API 请求和并发连接做基础限流；更严格的边缘限流建议在宿主机反代或防火墙配置。

Compose 模板把数据库迁移拆成一次性的 `migrate` 服务，应用服务通过 `depends_on: condition: service_completed_successfully` 等它成功退出后才启动；应用容器默认 `RUN_MIGRATIONS=0`，不会在每次重启时自动执行迁移。手工升级或单容器部署请先运行 `python manage.py migrate --noinput`（Compose 中为 `docker compose run --rm migrate`）再启动应用；仅在确认只有一个应用实例时，才可显式设置 `RUN_MIGRATIONS=1` 让入口脚本代为迁移。`CLEANUP_INTERVAL_SECONDS` 控制容器内过期 OIDC 登录记录的清理周期，默认 3600 秒，设为 0 可关闭（独立包使用同名变量）。

设备重装或系统重装后 UUID 会变化。所有已登记设备更换 UUID 都需要管理员确认，普通后台上报不会直接改写身份：

1. 在 Django 后台「设备」列表选中该设备，执行「允许所选设备重新登记（10 分钟）」。
2. 客户端再次上报系统信息时，服务端只把新 UUID 记为“待确认”，仍返回 `ID_NOT_FOUND`，原身份和在线状态保持不变。
3. 刷新设备列表，核对「待确认的新 UUID」与设备实际身份一致后，点击「待确认身份」列的「核对并确认…」，在确认页提交。
4. 设备随后重新上报即可恢复 `SYSINFO_UPDATED` 与在线状态；确认成功时窗口和待确认状态会一并清除。

如果确认页打开后候选又被其他请求替换，提交会被拒绝，需要刷新后重新核对。带有效 Bearer 且有设备管理权限的请求可以直接完成 UUID 更新，不需要走窗口。


## 6. Nginx 反向代理

```nginx
server {
    listen 443 ssl http2;
    server_name rd.example.com;

    ssl_certificate     /etc/letsencrypt/live/rd.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/rd.example.com/privkey.pem;

    client_max_body_size 12m;

    location /static/ {
        alias /opt/rustdesk-api/static/;
        expires 7d;
    }

    # 网页远控 WebSocket：应用本身没有 /ws 路由，由 hbbs/hbbr 的 21118/21119 提供
    # （容器内置 nginx 已处理；独立部署可 include deploy/nginx-webclient.conf.example）
    location ^~ /ws/id {
        proxy_pass         http://127.0.0.1:21118;
        proxy_http_version 1.1;
        proxy_set_header   Upgrade           $http_upgrade;
        proxy_set_header   Connection        "upgrade";
        proxy_set_header   Host              $http_host;
        proxy_read_timeout 3600s;
        proxy_buffering    off;
    }

    location ^~ /ws/relay {
        proxy_pass         http://127.0.0.1:21119;
        proxy_http_version 1.1;
        proxy_set_header   Upgrade           $http_upgrade;
        proxy_set_header   Connection        "upgrade";
        proxy_set_header   Host              $http_host;
        proxy_read_timeout 3600s;
        proxy_buffering    off;
    }

    location ^~ /ws/ {
        proxy_pass         http://127.0.0.1:21118;
        proxy_http_version 1.1;
        proxy_set_header   Upgrade           $http_upgrade;
        proxy_set_header   Connection        "upgrade";
        proxy_set_header   Host              $http_host;
        proxy_set_header   X-Real-IP         $remote_addr;
        proxy_set_header   X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header   X-Forwarded-Proto $scheme;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering    off;
    }

    location / {
        proxy_pass         http://127.0.0.1:21114;
        proxy_set_header   Host              $http_host;
        proxy_set_header   X-Real-IP         $remote_addr;
        proxy_set_header   X-Forwarded-For   $proxy_add_x_forwarded_for;  # BEHIND_PROXY=1 时按可信代理跳数从右侧取真实客户端 IP
        proxy_set_header   X-Forwarded-Proto $scheme;
        proxy_read_timeout 120s;
    }
}
```

`/console/` 是 hash 路由的单页应用，不需要额外的 `try_files` 规则；
如果改成了 history 路由，再加 `try_files $uri /console/index.html`。

## 7. 健康检查与监控

```bash
# 公网只返回 {"status":"ok"}；本机或带 HEALTH_TOKEN 才返回版本/数据库/缓存详情
curl -fsS https://rd.example.com/api/health
# {"status":"ok","version":"v2.0.0","database":"ok","cache":"ok",
#  "cache_backend":"redis","debug":false}
```

- 数据库异常 → HTTP 503，`status=error`，应触发告警；
- 缓存异常 → HTTP 200，`status=degraded`，提示 Redis 掉线但不摘流量；
- 建议负载均衡每 30 秒探活一次，并监控 `logs/app.log` 的 5xx 与登录 429。

### 部署自检

```bash
python manage.py doctor          # 密钥/域名/DEBUG/缓存/数据库/目录/控制台/账号逐项检查
python manage.py doctor --json   # 机器可读，适合接监控或发布流水线
```

任一项 FAIL 时退出码为 1，可直接作为发布门禁；WARN 只提示不阻断。

## 8. 备份与恢复

| 数据 | 方式 |
|---|---|
| SQLite | 停机或 `sqlite3 db/db.sqlite3 ".backup '/backup/db-$(date +%F).sqlite3'"` |
| MySQL | `mysqldump --single-transaction rustdesk > backup.sql` |
| 录像 | 历史归档目录 `RECORD_ROOT`（新上传已停用；按保留期清理） |
| PostgreSQL | `pg_dump -Fc rustdesk > backup.dump`；恢复用 `pg_restore -d rustdesk backup.dump` |
| 配置 | `.env`、nginx 配置、证书 |
| 密钥 | 独立备份 `secrets/` 或环境变量中的 `SECRET_KEY`/`SECRET_ENCRYPTION_KEY`；不要与 `data/` 数据备份存放在同一可读位置。丢失后 OAuth/OIDC 已保存密钥与 OIDC 令牌无法解密 |

恢复：先恢复数据库，再 `migrate`，最后放回历史录像归档目录；跨版本恢复前先读升级说明。

## 9. 升级流程

```bash
git pull
. .venv/bin/activate && pip install -r requirements.txt -r requirements-prod.txt
python manage.py migrate
npm --prefix frontend ci
npm --prefix frontend run build
python manage.py collectstatic --noinput
python manage.py doctor          # 升级后自检，FAIL 则不重启
systemctl restart rustdesk-api
curl -fsS https://rd.example.com/api/health
```

升级前先备份数据库并检查 `SECRET_KEY`。迁移会把旧版 32 位令牌的明文清空并转为 SHA-256 哈希（全部失效），所有客户端需要重新登录一次；使用过旧版初始密码的管理员需轮换密码。

本版本的数据迁移还会：

- `0025` 按 `rid` 去重 `RustDeskPeer`，只保留最小 id 的设备归属记录；升级前请确认重复记录中的备注/别名是否需要人工保留。
- `0026` 把 `expires_at=NULL` 的旧客户端令牌置为立即过期，升级后这些客户端需要重新登录；同时创建共享地址簿成员表和缓存表，并加密共享地址簿的遗留密码。
- `0027` 加密共享地址簿遗留密码，并清理个人地址簿中不再使用的明文 `password` 字段（个人簿 `rhash` 保留）。
- `0028` 把旧客户端令牌的明文列转换为 SHA-256 哈希并清空明文列；所有旧令牌需要重新登录，服务端不再保存可直接使用的 Bearer 明文。

## 10. 安全清单

- [ ] `SECRET_KEY` 已替换，且不进入版本库
- [ ] `DEBUG=0`，`ALLOWED_HOSTS` 为真实域名
- [ ] 全站 HTTPS，`HTTPS=1`、`BEHIND_PROXY=1`
- [ ] 多进程部署已配共享缓存（`CACHE_URL` 或 `CACHE_BACKEND=db`）
- [ ] 关闭自助注册（`ALLOW_REGISTRATION=0`），管理员用强密码
- [ ] `/admin/`、`/console/` 限制来源 IP 或加 VPN
- [ ] 历史录像归档目录的磁盘配额与保留策略
- [ ] 日志接入集中采集，保留 ≥30 天
- [ ] 定期备份数据库与录像，做过恢复演练
- [ ] 密钥目录/环境变量单独加密备份，不与数据目录放在同一可读位置
- [ ] 依赖定期升级（`pip list --outdated`、`npm audit`）
- [ ] 加密主密钥轮换（Python 版用 `python manage.py rotate_secrets --dry-run` / `python manage.py rotate_secrets`，Rust 版用 `rustdesk-api rotate-secrets --dry-run` / `rustdesk-api rotate-secrets`）先预检再执行；完成后从 `SECRET_ENCRYPTION_OLD_KEYS` 移除旧值并重启

## 11. 多进程 / 多实例注意事项

- 登录与匿名接口节流依赖缓存：LocMem 只在单进程内有效，**gunicorn 多 worker 必须配置共享缓存**：
  使用 `CACHE_BACKEND=db`（默认，零额外依赖）或 `CACHE_URL=redis://...`（推荐高并发场景），
  否则每个 worker 各算各的，等于没有节流。
- SQLite 只适合单机单写者；高并发或需要多实例时切 PostgreSQL（其次 MySQL）。
- 录像上传已停用，`RECORD_ROOT` 仅作历史归档目录，新部署不需要为录像准备共享存储。
- 会话存数据库（默认），多实例共享同一数据库即可。

## 12. 常见问题

| 现象 | 原因与处理 |
|---|---|
| `DEBUG=0` 后页面无样式 | 没跑 `collectstatic`，或 nginx 没配 `/static/` |
| 控制台刷新 404 | 只支持 `/console/`，不要直接访问 `/console/index.html` |
| 登录一直 429 | 触发了节流，等待 `LOGIN_LOCK_SECONDS`；确认 `CACHE_URL` 正常 |
| 上传录像 410 | 录像上传已停用（`/api/record` 返回 410）；请求体超过 10MB 由应用直接返回 400，nginx 侧另受 `client_max_body_size` 限制 |
| 健康检查 degraded | Redis 不可用，检查 `CACHE_URL` 与 redis 服务 |
| CSRF 403 | `CSRF_TRUSTED_ORIGINS` 没包含实际访问地址（含协议与端口） |
| 客户端心跳 404/500 | `api-server` 地址要指向本服务根路径，且公网可达 |

## 13. 容量与压测

### 压测方法

服务启动后执行（会创建临时账号，跑完自动删除）：

```bash
python manage.py bench_api --threads 16 --seconds 8 --base http://127.0.0.1:21114
```

### 本机实测（单进程 runserver + SQLite，16 并发；不同机器约 700–900 req/s）

| 场景 | 吞吐 | p50 | p95 |
|---|---|---|---|
| `/api/currentUser`（纯读） | 765–826 req/s | 19–20ms | 24–26ms |
| 心跳（优化前，每次 2 条 UPDATE） | 8.2 req/s | 238ms | 8.3s，9 个 500 |
| 心跳（优化后，同一设备 120 秒内不重复写） | 806–882 req/s | 18–19ms | 22–24ms |

### 心跳写放大控制

- 设备在线时间戳：最多每 `HEARTBEAT_DEVICE_TOUCH_SECONDS`（默认 120 秒）写一次；
  「在线」判定用 `DEVICE_ONLINE_SECONDS`（默认 300 秒），必须明显大于写库间隔，否则设备会在两次写库之间闪成离线；
- token 续期：剩余有效期不足 `HEARTBEAT_TOKEN_REFRESH_SECONDS`（默认 86400 秒，即 1 天）才写；
- 综合下来单台设备约 **2 分钟 1 次写库**（默认 `HEARTBEAT_DEVICE_TOUCH_SECONDS=120`），而不是每次心跳 2 次；
- SQLite 自动开启 WAL + busy_timeout（`api/db_pragmas.py`），没有 WAL 时写锁会让心跳直接雪崩。

### 容量估算（按客户端 15 秒心跳）

| 设备数 | 心跳 QPS | 建议部署 |
|---|---|---|
| 1,000 | 67 | 单机 SQLite 足够 |
| 10,000 | 667 | Postgres + gunicorn 2–4 worker（gthread） |
| 100,000 | 6,670 | 4–8 个 API 实例 + Postgres（PgBouncer）+ Redis |

### 扩展顺序（按性价比）

1. `DATABASE_TYPE=POSTGRES`（推荐）或 `MYSQL`，连接池交给 `DB_CONN_MAX_AGE` / PgBouncer；
2. `gunicorn -c deploy/gunicorn.conf.py`（默认 gthread，worker=CPU/2、每 worker 4 线程，压测后调整）；
3. 多进程/多实例配置共享缓存：`CACHE_BACKEND=db`（零依赖）或 `CACHE_URL=redis://...`；
4. nginx upstream 挂多个实例（会话在数据库里，天然无状态）；
5. 只有在单实例 CPU 打满、且数据库已不是瓶颈时，才考虑把心跳/审计拆成 Go 服务。
