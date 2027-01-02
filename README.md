# RustDesk API Server

[English](README_EN.md) · [部署指南](docs/deployment.md) · [网页远控](docs/webclient.md) · [客户端 API](docs/client_api_contract.md) · [控制台 API](docs/console_api.md) · [OIDC 登录](docs/oidc.md) · [Rust 后端](docs/rust_rewrite_plan.md)

为自建 RustDesk 提供账号、地址簿、设备与审计服务。API 默认由 Django 提供，另有接口、数据表与前端完全兼容的 **Rust 后端**（axum + rusqlite，见下文「Rust 后端」）。管理控制台使用 Vue 3 和 TDesign，支持浅色 / 深色 / 跟随系统主题与中英文切换。侧栏显示当前版本，设置页可一键检查 GitHub 上的新版本。

[![CI](https://github.com/yunxilyf/rustdesk-api/actions/workflows/ci.yml/badge.svg)](https://github.com/yunxilyf/rustdesk-api/actions/workflows/ci.yml)
![Python 3.12+](https://img.shields.io/badge/Python-3.12%2B-3776AB)
![RustDesk 1.5.x](https://img.shields.io/badge/RustDesk-1.5.x-0A5BE0)
[![MIT](https://img.shields.io/badge/License-MIT-green)](LICENSE)

## 控制台

| 概览 | 设备 |
| --- | --- |
| ![控制台概览](images/console_dashboard.png) | ![设备](images/console_devices.png) |
| **地址簿** | **用户** |
| ![地址簿](images/console_addressbook.png) | ![用户](images/console_users.png) |

- **客户端**支持登录、个人与共享地址簿、设备上报、连接及文件审计，并兼容旧版单地址簿。
- **网页远控（内置）**：与控制台共用登录态，无需二次登录；支持个人地址簿已存连接密码免密连接、设备在线状态实时查询，以及控制台与网页端双向退出登录与活跃连接即时断开。配置见 [docs/webclient.md](docs/webclient.md)。
- **管理员**可以管理账号、分配设备归属（默认由管理员在控制台分配；匿名上报的未归属设备不会仅凭客户端登录自动绑定到账号）、设置共享地址簿、分组和注册权限。
- **第三方登录（可选，可并存多个）**：标准 OIDC（Keycloak、Authentik、Entra 等）、Google、GitHub，控制台登录页始终显示已配置的按钮，客户端登录页默认不显示（设置 `OIDC_CLIENT_FLOW=1` 后才并列显示，见「从旧版升级」）；关闭「允许注册」后第三方授权只能登录已有账号。配置见 [docs/oidc.md](docs/oidc.md)。
- **存储**默认使用 SQLite。也支持 PostgreSQL 和 MySQL（PostgreSQL 驱动 `psycopg` 已内置在 Docker 镜像，本地直接安装需另装 `psycopg[binary]`；MySQL 需自行扩展镜像，见部署指南），多个工作进程可用 Redis 共享登录限流状态。

```mermaid
flowchart LR
  C["RustDesk 客户端"] -->|客户端 API| D["Django"]
  B["浏览器控制台"] -->|Session 和 CSRF| D
  D --> DB[("SQLite / PostgreSQL / MySQL")]
```

API 服务独立于 RustDesk 的 ID 和中继服务器。客户端的 ID、Relay 配置继续指向 hbbs、hbbr。

## 本地运行

需要 Python 3.12+ 和 Node.js 22。先安装后端依赖并准备本地配置。

```bash
python -m pip install -r requirements.txt
cp .env.example .env
python -c "import secrets; print('SECRET_KEY=' + secrets.token_urlsafe(50))"
```

将生成的 `SECRET_KEY` 写入 `.env`。PowerShell 中可用 `Copy-Item .env.example .env` 复制配置。初始化管理员时：交互运行会提示输入密码；Docker/CI 等非交互场景会生成随机密码并打印一次。

```bash
python manage.py migrate
python manage.py ensure_admin
npm --prefix frontend ci
npm --prefix frontend run build
python manage.py runserver 127.0.0.1:21114
```

打开 [控制台](http://127.0.0.1:21114/console/) 并使用刚创建的账号登录。本地开发可在另一终端运行 `npm --prefix frontend run dev`，通过 Vite 代理访问 API。

## Rust 后端（可选）

`rust/` 是一份与 Python 版**接口、业务表结构、前端、配置文件兼容**的 Rust 实现（axum 0.8 + tokio + rusqlite），可替换 Django 进程而无需改动客户端或前端（控制台会话表与 Django 遗留表不同，见下文）：

```bash
npm --prefix frontend ci && npm --prefix frontend run build
cd rust
cargo build --release --locked
STATIC_ROOT=../static SECRET_KEY=<与 .env 相同的随机长串> ./target/release/rustdesk-api
```

- 默认监听 `127.0.0.1:21114`（`BIND_ADDR` 可改），读取同样的 `.env`、`DATA_DIR/db/db.sqlite3` 与 `static/console/`；`secrets/` 只在带 `--features standalone` 的独立包启动时读取/生成，源码直跑需由环境提供 `SECRET_KEY`。表结构与 Python 迁移一致，首次连接空库时自动建表。
- 独立运行包：`python rust/deploy/package.py` 在 `rust/dist/` 生成 `rustdesk-api-server-<版本>-<平台>-rust.zip|tar.gz`（带 `-rust` 后缀，不覆盖 Python 包），解压即用，首次启动生成密钥、初始化密钥并解压内置网页远控。
- 容器镜像：预构建镜像发布在 GHCR 的 `-rust` 后缀标签（`ghcr.io/yunxilyf/rustdesk-api:latest-rust`，版本标签形如 `2.0.0-rust`），与 Python 版的 `latest` 互不覆盖；也可本地构建 `docker build -f rust/Dockerfile -t rustdesk-api:rust .`。入口脚本与 Python 镜像同构（nginx + 单端口 `21114`）；预构建镜像目前仅 `linux/amd64`（Python 版为 amd64 + arm64）。
- 环境变量除 `.env.example` 标注「仅 Rust 后端」的几项（`BIND_ADDR`、`STATIC_ROOT`、`CLEANUP_INTERVAL_SECONDS` 等）外与 Python 版相同；`CSRF_TRUSTED_ORIGINS` 与 `LOG_LEVEL` 目前仅 Python 版使用（Rust 的 CSRF 只做双提交 Cookie/Header 校验，不校验来源）。
- 从 Python 版迁移：停服后运行 `rustdesk-api migrate-legacy`（加 `--dry-run` 可预览），备份数据库、迁移控制台会话并删除 `django_*` / `auth_*` 等遗留表；迁移后原会话继续有效。全新部署的库不再创建 Django 遗留表。
- 与 Python 版的已知差异：控制台会话存于 `rustdesk_session` 表（未运行迁移命令时需重新登录一次）、不提供 Django admin（`/admin/*` 统一转到控制台）。缓存与限流默认使用与 Python 相同的 `rustdesk_cache` 表（`CACHE_BACKEND=db`，键与值格式互通；`CACHE_BACKEND=locmem` 可改用进程内缓存），不支持 Redis，仅支持 SQLite。完整说明见 [docs/rust_rewrite_plan.md](docs/rust_rewrite_plan.md)。

## 免安装运行包

不想装 Docker / Python 时，可直接下载 GitHub Releases 里的独立运行包：

- `rustdesk-api-server-<版本>-linux-x86_64.tar.gz`：解压后 `./rustdesk-api-server`
- `rustdesk-api-server-<版本>-windows-x64.zip`：解压后双击 `rustdesk-api-server.exe`
- Rust 版对应 `rustdesk-api-server-<版本>-<平台>-rust.tar.gz|zip`（见「Rust 后端」）

首次启动会在可执行文件旁创建 `data/`、自动解压内置网页远控并生成密钥，默认监听 `21114`；详见[独立运行说明](deploy/README-STANDALONE.md)。打 tag（`v*`）时 GitHub Actions 会自动构建并附到 Release。

## 容器部署

GitHub Actions 构建 Linux amd64 和 arm64 镜像。预构建镜像已包含控制台。

| 镜像仓库 | 地址 |
| --- | --- |
| GHCR | `ghcr.io/yunxilyf/rustdesk-api:latest` |
| Docker Hub | `yunxi666/rustdesk-api:latest` |

下载 [Compose 模板](deploy/docker-compose.quickstart.yml) 和 [.env 示例](.env.example)，分别保存为 `docker-compose.yml` 和 `.env`。填好随机 `SECRET_KEY` 后执行以下命令。

```bash
mkdir -p data/db data/records data/logs webroot
sudo chown -R 10001:10001 data webroot  # Linux 需要；Docker Desktop 可跳过
docker compose up -d
docker compose exec rustdesk-api python manage.py ensure_admin
curl -fsS http://127.0.0.1:21114/api/health
# 控制台：http://127.0.0.1:21114/console/
# 网页远控：登录控制台后点侧栏「网页远控」（镜像已内置，无需另配 nginx）
```

快速开始模板把 21114 发布到所有网卡（`0.0.0.0`），便于内网试用；请用防火墙限制来源，或按部署指南前置 HTTPS 反向代理后再开放公网。生产模板 `deploy/docker-compose.prod.yaml` 默认只绑定 `127.0.0.1`。配置反向代理时设置 `ALLOWED_HOSTS`、`CSRF_TRUSTED_ORIGINS`、`HTTPS=1` 和 `BEHIND_PROXY=1`，并把客户端的 API 服务器指向该 HTTPS 地址。

从源码构建时，在仓库根目录准备 `.env`，创建并授权数据目录（Linux 下 `mkdir -p data/db data/records data/logs webroot && sudo chown -R 10001:10001 data webroot`），然后运行 `docker compose --env-file .env -f deploy/docker-compose.prod.yaml up -d --build`。构建镜像会从 `frontend/` 生成控制台资源。详细配置见 [生产部署指南](docs/deployment.md)。

Compose 会先运行一次性的 `migrate` 服务，成功后才启动应用容器；应用容器默认不会在重启时自动迁移。升级或手工部署时请先执行迁移（`docker compose run --rm migrate` 或 `python manage.py migrate --noinput`），确认成功后再启动服务。

## 从旧版升级

- 生产启动需要部署方配置的随机 `SECRET_KEY`。使用过旧版默认管理员密码的实例，应轮换该密码。
- **客户端轮询式第三方登录默认关闭**：该流程无法让服务端确认轮询方就是完成登录的浏览器，存在登录链接被转发后令牌被他人取走的风险。控制台网页第三方登录不受影响；如确实需要客户端 OIDC 登录，请评估风险后显式设置 `OIDC_CLIENT_FLOW=1`，此时发起、回调和轮询还必须来自同一来源 IP。
- 旧版 32 位客户端令牌不再兼容：升级后所有客户端需要重新登录一次，登录后签发新的随机令牌（43 位，30 天滑动续期；绝对有效期默认 90 天 `TOKEN_ABSOLUTE_TTL_SECONDS`，到期必须重新登录）。
- 管理员初次初始化使用 `ensure_admin`。需要从网页初始化时，先配置独立的 `WEB_SETUP_TOKEN`，完成后清除。
- 历史录像上传已停用。切换授权在实现设备签名验证前返回拒绝。已有录像文件可继续作为历史数据归档。

## 开发与验证

```bash
ruff check .
ruff format --check .
python manage.py check
python manage.py doctor
npm --prefix frontend run build

# Rust 后端
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --manifest-path rust/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path rust/Cargo.toml --locked
```

| 目录 | 内容 |
| --- | --- |
| `api/` | 客户端与控制台视图、设备权限、数据模型 |
| `rustdesk_server_api/` | Django 项目配置和启动入口 |
| `frontend/` | 控制台源码、图标和依赖锁文件 |
| `deploy/` | 容器、反向代理和服务配置 |
| `rust/` | Rust 后端（可选实现）、`schema_v1.sql`、`Dockerfile` 与打包脚本 |
| `docs/` | API 契约与部署说明 |

控制台构建输出写入本地 `static/console/`，可由相同的前端源码和锁文件重新生成。测试代码由维护者本地保留，不随仓库分发。

## 致谢与许可

感谢 [RustDesk](https://github.com/rustdesk/rustdesk) 及社区。本项目依据 RustDesk 1.5.x 客户端行为独立实现 API 和控制台，采用 [MIT License](LICENSE)。网页远控使用独立的预构建组件（基于 temandroid/rustdesk-web，**AGPL-3.0**），编译好的站点包放在 `deploy/web/`（源码不进入本仓库），用本仓库 `Dockerfile` 构建的镜像会内置该包并在首次启动时自动解压；部署与配置见 [docs/webclient.md](docs/webclient.md)。
