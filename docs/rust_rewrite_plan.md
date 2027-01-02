# Rust 重构规划（v2.0）

> 分支：`feat/rust-rewrite-2.0`　｜　基线：v1.2.6（commit 82a03ba）　｜　目标版本：v2.0.0
> 本文是 2.0 重写的实施依据；与 `AGENTS.md` 冲突处以 `AGENTS.md` 为准。

## 0. 结论摘要

- 现状：Python 后端约 7300 行（Django 6.1 + DRF 无，纯视图）、Vue 3 控制台约 6100 行、19 张业务表、32 个迁移、5 个管理命令（`ensure_admin`、`doctor`、`rotate_secrets`、`cleanup_expired_logins`、`bench_api`）。
- 重写范围：**只重写服务端**（HTTP 层 + 业务逻辑 + 数据访问 + OIDC + 网页远控支持 + CLI）；前端 Vue 控制台原样保留，由 Rust 服务托管静态文件。
- 估算：Rust 代码约 1.1–1.5 万行（含测试），单人全职 6–9 周，2 人 4–5 周，3 人 3–4 周。
- 核心约束：**37 组客户端契约**（`docs/client_api_contract.md`）与 **44 个控制台 API 方法+路径组合**（26 个路径，`docs/console_api.md`）字节级不变；数据库表结构原地复用，可接管现有 v1.x 库；环境变量同名同义。
- 最大隐性成本（必须逐字节复刻，否则数据不可用）：① Django 密码哈希 `pbkdf2_sha256$1500000$...`；② `secret_store` 的 Fernet `enc:v2:<kid>:` 密文与轮换；③ 会话/CSRF 机制；④ OIDC 的 SSRF 防护；⑤ SQLite/MySQL/PostgreSQL 三数据库方言。
- 落地状态（2027-01）：Rust 后端已实现全部客户端接口（37 组契约 + 3 个网页远控扩展）、44 个控制台 API 方法+路径组合（26 个路径）、OIDC 登录闭环、独立包/容器/多端构建与 `migrate-legacy`；与 Python 双跑差异 0（含 1574 条差分模糊用例全部一致）；缓存与限流共用 Python 的 `rustdesk_cache` 表。见 §13.10、§13.11。

## 1. 目标与非目标

### 目标

1. 用 Rust 实现 2.0 服务端，对外行为与 v1.2.6 等价（同路径、同方法、同状态码、同响应字节）。
2. 原地接管 v1.x 数据库：表名、列名、类型、时间格式不变，不要求数据迁移。
3. 配置兼容：`.env` 与全部环境变量同名同义（`DEBUG`、`SECRET_KEY`、`TOKEN_TTL_SECONDS`、`DATABASE_TYPE` … 见 `rustdesk_server_api/settings.py`）。
4. 部署形态不变：Docker 镜像（端口 21114，nginx 反代 21115）、`deploy/standalone.py` 免安装包改为单二进制、nginx 模板与 Web 远控预构建包沿用。

### 非目标

- 不重写 hbbs / hbbr；不新增功能（`strategy` 下发、`switch-grant` 签名校验维持现状）。
- 不重写前端（Vue 3 + TDesign），仅保持 `/console/` 静态资源可访问。
- 不保留 Django Admin（见决策点 D1）；`/admin/` 由控制台 + CLI 替代。
- 不保留 Python 侧测试框架；`api/tests` 的用例语义迁到 Rust 集成测试（本地保留、不入库）。

## 2. 技术选型

> 下表已按 2027-01-02 实际落盘的依赖更新（`rust/Cargo.toml`、`rust/Cargo.lock`）。原方案曾选 `sqlx` 三数据库、`DashMap`、`redis`、`clap`，均未采用；workspace 结构等旧描述见 §3 的现行说明。

| 领域 | 选型 | 说明 |
| --- | --- | --- |
| HTTP | `axum` 0.8 + `tokio` 1 + `tower`/`tower-http` | 路由、中间件（CSP/安全头、限流）、`ServeDir` 静态托管 |
| 数据库 | `rusqlite` 0.44（bundled）+ `r2d2` 0.8 + `r2d2_sqlite` 0.39 | 直接执行 SQL；**仅 SQLite**（原方案 sqlx 三数据库已放弃，见 §11.4） |
| 密码 | `pbkdf2` + `hmac` + `sha2` | 复刻 Django `pbkdf2_sha256$<iterations>$<salt>$<b64>`；库中实测为 **1500000** 轮，校验时必须按存储的迭代数计算 |
| 加密 | `aes` 0.8 + `cbc` 0.1 + `hmac` 0.12 自实现（未引入 fernet crate） | 复刻 `secret_store`：`enc:v2:<kid>:<token>`、`enc:v1` 兼容读、`SECRET_ENCRYPTION_OLD_KEYS` 轮换 |
| 会话 | 自实现，存 `rustdesk_session` 表（`migrate-legacy` 可从 `django_session` 迁移） | Cookie 名 `sessionid`，`HttpOnly`、`SameSite=Lax` |
| CSRF | 双提交 Cookie：`csrftoken` + 头 `X-CSRFToken` | 前端 `frontend/src/api.js` 只从 Cookie 读值并回传，格式自定 |
| 限流 | `rustdesk_cache` 表（`CACHE_BACKEND=db` 默认，与 Python 共用）或进程内 `locmem` | 对应 `LOGIN_MAX_ATTEMPTS`、`SYSTEMINFO_RATE_LIMIT` 等；**不支持 Redis**（`CACHE_URL` 配 Redis 启动报错） |
| OIDC/OAuth | `reqwest` 0.12（手写授权码 + PKCE + ID Token 校验） | 保留 `oidc.py` 的 SSRF 防护（解析→校验私有网段→固定 IP 连接、重定向校验） |
| 日志 | `eprintln!`（stdout/stderr） | 未引入 `tracing`；`LOG_LEVEL` 仅 Python 侧使用 |
| CLI | 手写 `match`（`standalone.rs::cli_dispatch`） | 子命令：`--version`/`-V`、`render-nginx`、`install-web`、`migrate-legacy`、`rotate-secrets`、`cleanup-expired`；`ensure_admin`/`doctor`/`bench_api` 仅 Python 侧保留 |
| 时间 | `time` | `USE_TZ=False`、`TIME_ZONE=Asia/Shanghai`，库中存 **naive 本地时间**，Rust 侧统一 `util::LocalDateTime`（`PrimitiveDateTime`）；格式化/解析在 `util::fmt_dt`、`util::parse_dt` 等函数里对齐 Django 的文本形态（§20.2） |

## 3. 代码结构

```text
rust/
├── Cargo.toml                  # 单包（package name = rustdesk-api），无 workspace
├── Cargo.lock                  # CI 用 --locked
├── schema_v1.sql               # 19 张 api_* 表 + 33 个索引（include_str! 编进二进制）
├── common_passwords.txt        # Django 常见密码表（密码校验）
├── Dockerfile                  # 三阶段：node 构建前端 → cargo build → debian + nginx
├── deploy/                     # entrypoint.sh、package.py
└── src/                        # 扁平 22 个 .rs，约 1.72 万行
    ├── main.rs                 # 启动、路由表、静态托管
    ├── config.rs               # 环境变量解析（与 settings.py 对应）+ APP_VERSION
    ├── state.rs                # AppState（池、缓存、SecretStore、HTTP 客户端）
    ├── req.rs / util.rs        # 请求解析（Ctx）、时间格式化/解析、响应助手
    ├── db.rs                   # r2d2 连接池、schema 引导、ensure_v2_tables（rustdesk_cache / rustdesk_session）
    ├── models.rs / services.rs # 用户/设备读取与序列化、地址簿权限与标签
    ├── auth.rs / crypto.rs / throttle.rs / security.rs / cache.rs / tag_colors.rs
    ├── api_client.rs           # 客户端 API（views_api.py / views_pro.py 客户端部分 / views_front.py）
    ├── api_ab.rs               # 新版地址簿、设备、分组、CLI
    ├── api_oidc.rs             # OIDC/OAuth 四入口与 token 校验
    ├── console_api.rs          # 控制台 API（26 个路径，CSRF 校验）
    ├── web.rs                  # /console/、/static/、/web/ 静态托管
    ├── standalone.rs           # 独立包引导、CLI 分发、nginx 渲染
    ├── migrate.rs              # migrate-legacy（会话迁移 + 遗留表清理）
    └── rotate.rs               # rotate-secrets
```

模块按领域归并（不是每个 `api/*.py` 对应一个 `.rs`）：客户端接口在 `api_client.rs` / `api_ab.rs` / `api_oidc.rs`，控制台接口在 `console_api.rs`。单元测试写在各模块末尾的 `#[cfg(test)]` 中（共 40 条），没有独立的 `tests/` 目录。

## 4. 数据库兼容策略（重点）

- 表名沿用 Django 默认命名：`api_userprofile`、`api_rustdesktoken`、`api_rustdeskpeer`、`api_rustdesktag`、`api_rustdesdevice`、`api_connlog`、`api_filelog`、`api_addressbook`、`api_addressbookmember`、`api_addressbooktag`、`api_addressbookpeer`、`api_devicegroup`、`api_devicegrouppeer`、`api_devicerecord`、`api_switchgrant`、`api_systemsetting`、`api_oidclogin`、`api_oauthprovider`、`api_useroauth`（19 张）。
- 全新库只建 19 张 `api_*` 表（`rust/schema_v1.sql` 一次建好）加两张运行时表 `rustdesk_cache`、`rustdesk_session`（`db.rs::ensure_v2_tables`）；**不再创建** `django_session`、`django_content_type`、`auth_*`、`django_migrations` 等 Django 遗留表，从 Python 版切换的库由 `migrate-legacy` 删除遗留表（§14）。
- 不新增 Django 迁移；Rust 侧没有独立迁移框架（不使用 `_sqlx_migrations`）。v2 需要的新索引已同步写入 `schema_v1.sql` 与 Python 迁移（如 `api/migrations/0032_device_rid_update_index.py`）。
- 时间字段：naive 本地时间（`YYYY-MM-DD HH:MM:SS[.ffffff]`），统一 `util::LocalDateTime`（`time::PrimitiveDateTime`，§20.2）。
- SQLite：`PRAGMA journal_mode=WAL`、`busy_timeout=20s`、`foreign_keys=ON`（对照 `settings.py` 的 `SQLITE_TIMEOUT=20`）；仅 SQLite，无 MySQL/PostgreSQL 方言层。
- 并发控制：令牌续期等 CAS 用 `UPDATE ... WHERE pk=? AND expires_at=?` 判断受影响行数。
- 两个服务共用同一库时：schema 变更只能由 v1 迁移执行；v2 只读结构、按需补建自己的运行时表与索引。

## 5. 里程碑与工作量

| 阶段 | 内容 | 工期（单人） | 产出/验收 |
| --- | --- | --- | --- |
| P0 基线 | 冻结契约：把 39 条客户端接口 + 44 条控制台接口写成黄金用例清单；用 Python 版录制真实响应（状态码/Content-Type/body 字节）作为快照 | 1–2 天 | `rust/contracts/*.json` 快照 + 清单 |
| P1 骨架 | workspace、配置解析、日志、错误处理、SQLite 连接池、静态托管、安全头/CSP、CSRF/Session 中间件、`/api/health` | 3–5 天 | 服务可启动，health 与静态资源 200 |
| P2 客户端 API | 认证（43 位 token、SHA-256 存储、30 天滑动续期、web-session HMAC 派生）、login/logout/currentUser/login-options、sysinfo/sysinfo_ver/heartbeat（含 UUID 待确认流程与限流）、audit×4、旧版 ab×2、新版 ab×12、users/peers/peers_online/device-group、switch-grant、record(410)、devices/cli、devices/deploy | 8–12 天 | 客户端契约 37 组全绿 |
| P3 控制台 API | 44 个 `/api/console/*`：setup/register/login/logout/me/password、settings/version/stats、users、devices、addressbooks（含 peers/tags/members）、groups、logs、login-options；权限模型（is_admin、地址簿 rule 与成员权限 1/2/3） | 8–12 天 | 控制台接口全绿，Vue 页面可用 |
| P4 OIDC/网页远控 | `oidc.py`+`oauth.py`：state 表、PKCE、回调、SSRF 防护、自动注册/绑定；`webclient.py`：`/api/webclient/auth`、`config.js`、web-session token、cookie 清除 | 5–8 天 | 第三方登录与 `/web/` 可用 |
| P5 运维/部署 | CLI 子命令、doctor、rotate-secrets、cleanup、Dockerfile（node 构建前端 + cargo release）、entrypoint 改造、单二进制替代 PyInstaller、nginx 模板沿用 | 3–5 天 | 镜像可构建、可替换运行 |
| P6 测试与切换 | 集成测试、双跑对比（同请求打 Python 与 Rust 做 diff）、nginx 灰度、整站切换、观察期、下线 Python | 5–8 天 | 见 §8 验收标准 |
| **合计** | | **33–52 人天（6–9 周）** | 2 人并行 4–5 周，3 人 3–4 周 |

## 6. 测试策略

1. **契约快照对比**：P0 录制的 Python 响应作为基准，Rust 集成测试逐条断言 `status / Content-Type / body 字节`。重点：`sysinfo` 纯文本 `SYSINFO_UPDATED`、地址簿写操作 200 空正文、`audit` 2xx 空正文、`conn/active` 顶层 JSON 字符串、`login-options` 为数组、列表必须带 `total`。
2. **数据兼容测试**：用 v1.2.6 的真实 SQLite 库副本启动 v2，验证老账号密码可登录（pbkdf2 1500000 轮）、OAuth secret 可解密（v1/v2 密文 + 轮换）、token 续期与过期、UUID 待确认流程。
3. **集成测试**：`tower::ServiceExt::oneshot` 直调路由，临时 SQLite 库；覆盖正常/未授权/参数非法三类。
4. **双跑对比**：同一 DB 副本分别启动 Python 与 Rust，用脚本回放同一组请求，diff 响应。
5. **质量门禁**：`cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`；大改动再跑 `bench_api` 对比吞吐（不得低于现版）。

## 7. 风险清单

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| Django 行为细节复刻偏差（JSON 键顺序、Content-Type、空正文、CSRF/Session） | 客户端静默判失败 | 黄金快照对比；逐文件对照移植 |
| 密码/加密格式不兼容 | 全员无法登录 / OAuth 配置解不开 | 用真实库样本做 round-trip 测试；保留旧格式只读兼容 |
| 三数据库方言差异 | MySQL/PG 下 SQL 报错 | 先 SQLite → PostgreSQL → MySQL；方言封装 + CI 矩阵 |
| 多实例限流不一致 | 限流失效 | 内存实现 + 可选 Redis（`CACHE_URL`） |
| 工期长、中途停滞 | 半成品无法交付 | 分阶段可独立验收；客户端 API 优先；每阶段可合回 main |
| 失去 Django Admin | 运营操作缺入口 | 决策点 D1；必要时补最小管理页 |
| 时区（USE_TZ=False / Asia/Shanghai） | 时间比较错误 | 统一 `NaiveDateTime` + 本地时区，测试覆盖 |
| 静态资源/CSP 细节 | 控制台/网页远控白屏 | 对照 `security_headers.py` 与 nginx 模板逐项核对 |

## 8. 验收标准

- [ ] 39 条客户端接口 + 44 个控制台 API 的黄金对比测试全部通过（状态码、Content-Type、body 字节一致）。
- [ ] 用 v1.2.6 真实数据库副本启动 v2：登录、心跳、地址簿 CRUD、控制台各页面均正常。
- [ ] 老账号可直接登录（pbkdf2 兼容）；OAuth secret 可解密；令牌续期/过期行为一致。
- [ ] Docker 镜像可构建并替换现有容器运行；单二进制免安装包可运行。
- [ ] `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test` 全绿。
- [ ] 压测吞吐不低于 v1.2.6。
- [ ] 文档同步：`README.md`、`README_EN.md`、`docs/deployment.md`、`docs/client_api_contract.md`、`docs/console_api.md`、`AGENTS.md`（技术栈章节）。

## 9. 待确认决策

| 编号 | 问题 | 建议 |
| --- | --- | --- |
| D1 | Django Admin（`/admin/`）是否保留？ | 不保留，用控制台 + CLI 替代；如需要再补最小管理页 |
| D2 | 三数据库的优先级 | **已决**：v2.0 仅 SQLite（rusqlite）；PostgreSQL / MySQL 不在 v2.0 范围（原建议“先 SQLite + PostgreSQL，MySQL 随后”已放弃） |
| D3 | 现有控制台会话是否强制重登？ | 允许重登（Cookie 签名不兼容），实现成本最低；若要免重登则需复刻 Django `django.contrib.sessions` 的签名与序列化 |
| D4 | 切换方式 | nginx 按路径/按 header 灰度 → 整站切换 → 观察 1–2 周 → 下线 Python |
| D5 | 前端是否改动 | 不改，仅由 Rust 托管 `/console/` 与 `/static/` |
| D6 | 目录名与 crate 名 | `rust/` 目录，二进制 `rustdesk-api`，crate 名 `rustdesk-api-server` |

## 10. 分支与提交约定

- 分支：`feat/rust-rewrite-2.0`（已创建），所有 2.0 开发在此分支进行；每个 Phase 结束可合并回 `main`（不接入默认部署）。
- 提交信息：Conventional Commits，例如 `feat(rust): scaffold axum server`、`feat(rust): client token auth`。
- 不自动 commit / push：需要用户明确指令。
- 发布时把 `version.py` 的 `APP_VERSION` 改为 `v2.0.0`，`Cargo.toml` 同步 `2.0.0`。
- 现有 Python 代码在切换完成前保持可运行，不删除；切换后再单独清理。

---

## 11. 实施进展与验证（阶段一完成）

### 11.1 已落盘代码（`rust/`）

> 下表为阶段一快照（行数为快照时的值）；现行文件清单与规模见 §3 与 §20：22 个 `.rs`、约 1.72 万行，另含 `cache.rs`、`migrate.rs`、`rotate.rs`。

| 文件 | 行数 | 对应 Python |
| --- | --- | --- |
| `src/main.rs` | 211 | `rustdesk_server_api/urls.py` 路由表 |
| `src/config.rs` | 386 | `rustdesk_server_api/settings.py` + `env.py` |
| `src/db.rs` | 91 | `api/models_*.py` + `migrations`（表结构由 `schema_v1.sql` 一次建好） |
| `src/models.rs` | 244 | `models_user.py` / `models_work.py` 的读取与序列化 |
| `src/services.rs` | 383 | `api/ab_service.py`（权限、标签、地址簿解析） |
| `src/crypto.rs` | 351 | Django `pbkdf2_sha256` + `Fernet`(enc:v2:<kid>) + token 哈希 |
| `src/auth.rs` | 324 | `client_auth.py` + `webclient.py` + Django Session/CSRF |
| `src/throttle.rs` | 143 | `api/throttle.py` |
| `src/api_client.rs` | 1793 | `views_api.py` + `views_pro.py` 客户端部分 + `views_front.py` |
| `src/api_ab.rs` | 1511 | `views_pro.py` 新版地址簿/设备/CLI 部分 |
| `src/api_oidc.rs` | 2456 | `views_pro.py` OIDC 四入口 + `api/oidc.py` |
| `src/console_api.rs` | 4073 | `console_api.py`（26 个路由，含 CSRF 校验） |
| `src/web.rs` | 243 | `/console/`、`/static/`、`/web/` 静态与网页远控托管 |
| `src/security.rs` | 174 | Django `SecurityMiddleware` + 安全响应头 + `ALLOWED_HOSTS` |
| `src/standalone.rs` | 909 | `deploy/standalone.py` + `deploy/entrypoint.sh` 的独立包/子命令逻辑 |
| `src/req.rs` / `util.rs` / `state.rs` / `tag_colors.rs` | 229 / 148 / 93 / 93 | 请求解析、时间格式、缓存、标签色 |

路由覆盖：客户端 39 组（含 `/api/oidc/*` 4 组）、控制台 26 组、静态与网页远控 7 组，与 `api/urls.py` 一一对应（每组同时注册有无尾斜杠两种形态）。

### 11.2 本地验证（`tests/local/`，不入库）

| 脚本 | 做法 | 结果 |
| --- | --- | --- |
| `dual_run.py` | 同一份迁移后的库副本分别喂给 Python `runserver` 与 Rust 二进制，逐条比对状态码 / Content-Type / 规范化 body（token→`<TOKEN>`、时间→`<DT>`、guid→`<GUID>`、端口→`<PORT>`）。含 9 条匿名请求、19 步控制台会话、7 组负向流程（缺 CSRF、未登录、非管理员、参数非法、setup 已完成、注册关闭）、22 步 CRUD 写路径 | 除 `/api/health` 的 `cache_backend` 外全部一致 |
| `probe_v2.py` | 各自全新库跑 setup → 开注册 → 注册 → 49 条客户端接口 | 两侧都是 36/49，失败条目完全相同（RECORD 停用、DEPLOY 未启用等环境开关） |
| `console_smoke.py` | 控制台登录 + 各列表 + 地址簿/分组/用户 CRUD + 登出 | 两侧都是 23/23 |
| `_dev/oidc_parity.py` | 写入 github provider 后对照 9 个 OIDC 入口 | 全部一致（跳转、错误提示、清除配置） |

### 11.3 有意保留的差异

> 注：第 1 条（`cache_backend=memory`）已在 §13.4 对齐为与 Python 相同的 `db`（`CACHE_BACKEND=locmem` 时才是 `locmem`）；其余条目以 §13、§16、§18 的说明为准。

1. （已过时，见 §13.4）`/api/health` 的 `cache_backend` 为 `memory`（Rust 用进程内缓存，暂不支持 Redis/`CACHE_URL`）。
2. CSRF 校验失败：Django 返回 HTML 403 页，Rust 返回 `{"ok":false,"msg":"CSRF 校验失败"}` 403；状态码一致，前端只判状态。
3. JSON 键顺序按字典序（`serde_json::json!` 的 BTreeMap），语义等价。
4. 会话存新表 `rustdesk_session`，Cookie 值不复刻 Django 签名 → 升级后需重新登录（对应决策 D3）。
5. 控制台写路径已包显式事务/upsert（地址簿、联系人、标签、成员、改密、重置密码、用户）；`/api/devices/cli` 仍忽略 `add_tag` 失败（与 Python 吞异常一致）。
6. OIDC：SSRF 校验时每次请求新建 `reqwest::Client`；控制台 `next` 跳转用 HttpOnly Cookie 暂存；RSA 验签自实现。

### 11.4 实现进度与未完成项

- 已完成：`cargo test` 20 条单测全绿（含 standalone 模块的归档安全与端口校验；`crypto.rs` 钉死 Django pbkdf2 哈希、Python 生成的 Fernet 密文与 `derive_web_token` 向量、SecretStore 轮换；`util.rs` 时间格式；`tag_colors.rs` 颜色归一化）。
- 已完成：`cargo fmt --check` 与 `cargo clippy -- -D warnings` 均通过；`cargo build --release` 产出 6.9 MB 单二进制（`rust/target/release/rustdesk-api.exe`），并用该 release 二进制复跑 `console_smoke.py`（23/23）与 `probe_v2.py`（36/49，与 Python 一致）。
- PostgreSQL / MySQL 方言（当前仅 SQLite + rusqlite，方案里原写 sqlx）。
- 已完成（见第 12 节）：`rust/Dockerfile` 多阶段镜像、`rust/deploy/entrypoint.sh` 容器入口、`rust/deploy/package.py` 单二进制免安装包、`standalone-rust.yml` / `docker-rust.yml` 工作流。
- 已完成：`README.md` / `README_EN.md`（「Rust 后端」小节与开发命令）、`docs/deployment.md`（§2.2 与 §3 变量说明）、`.env.example`（仅 Rust 变量）、`docs/console_api.md` / `docs/client_api_contract.md` / `docs/oidc.md` / `docs/webclient.md` / `AGENTS.md` 已同步两种实现。
- 压测与切换方案（nginx 灰度、整站切换、观察期）。


---

## 12. 多端构建（Rust 版与 Python 版并行发布）

目标：同一套部署方式（独立运行包 / 容器镜像）都提供 Rust 实现，环境变量、目录结构、端口、接口完全一致，
用户替换二进制或镜像即可切换，数据目录无需迁移。

### 12.1 独立运行包

- 打包：`python rust/deploy/package.py`（`--skip-build` 复用已有构建）。内部执行 `cargo build --release --features standalone --locked`，
  把 `rustdesk-api` 改名为 `rustdesk-api-server(.exe)`，连同 `static/`、`deploy/web/`、`README-STANDALONE.md`、`.env.example`、`LICENSE`
  放进 `rust/dist/rustdesk-api-server/`，压缩为 `rustdesk-api-server-{版本}-{平台}-rust.{tar.gz|zip}` 并写 `.sha256`。
  归档名比 Python 版多 `-rust` 后缀，避免 Release 资产互相覆盖；目录内文件名一致，解压覆盖即可原地替换。
- 运行语义（`rust/src/standalone.rs`，对应 `deploy/standalone.py`）：`.env` → `DATA_DIR`（默认 `data/`）、`SECRETS_DIR`（默认 `secrets/`）、
  建 `data/{db,records,logs}`、`secrets/secret_key` 与 `secrets/encryption_key`（`token_urlsafe(50)`，旧 `data/secret_key` 自动迁移）、
  `data/setup_token`（`token_urlsafe(32)`，已有用户时启动即删除并清掉 `WEB_SETUP_TOKEN`）、默认 `ALLOWED_HOSTS`（回环 + 局域网 IP + 主机名）、
  `HOST:PORT`（默认 `0.0.0.0:21114`）、首次启动把 `deploy/web/rustdesk-web-*.tar.gz` 校验 SHA-256 后解压到 `data/webroot/web`、
  启动横幅、`OPEN_BROWSER`、`CLEANUP_INTERVAL_SECONDS`（默认 3600，后台清理 OIDC 登录记录）。
- 环境变量 `RUSTDESK_STANDALONE=0/1` 可覆盖编译期特性（对应 Python 的 `sys.frozen`）。
- 命令行子命令：`--version`、`render-nginx [模板] [输出]`、`install-web --webroot DIR --pkg FILE [--force]`、`cleanup-expired`。
- 实测（`tests/local/standalone_rust.py`，28 项）：首次启动建目录/密钥/解压网页远控/横幅含初始化密钥；`/api/health` 200、`/console/` 200、
  `/web/` 302→`/console/?next=/web/`、`/web/rd-config.js` 401、`/api/webclient/auth` 401；用横幅里的密钥完成 setup 创建管理员；
  重启后密钥不变、`data/setup_token` 被删除、横幅不再显示初始化密钥、原账号可登录。源码目录与 `package.py` 打出的 dist 目录各跑一遍均全绿。
- 归档安全：`extract_tar_gz` 只接受普通文件/目录，拒绝绝对路径、盘符、`..` 与符号链接（单测构造恶意 tar.gz 验证）。

### 12.2 容器镜像

- `rust/Dockerfile`（在仓库根目录构建：`docker build -f rust/Dockerfile -t rustdesk-api-rust:local .`）：
  1. `node:22.23.2-bookworm-slim` 构建控制台（与根 `Dockerfile` 相同命令）；
  2. `rust:1-bookworm` + `pkg-config libssl-dev` 执行 `cargo build --release --locked`（`schema_v1.sql`、`common_passwords.txt` 经 `include_str!` 编进二进制）；
  3. `debian:bookworm-slim` + `nginx`、`ca-certificates`、`libssl3`、`tzdata`；非 root 用户 `app`(10001)；`EXPOSE 21114`；入口 `/app/deploy/entrypoint.sh`。
  目录与 Python 镜像一致：`/app/{db,records,logs,webroot,static/console,deploy}`，`WORKDIR /app` 使 Rust 默认路径直接对齐（`db/db.sqlite3`、`logs/`、`webroot/web`、`static`）。
- `rust/deploy/entrypoint.sh` 与 `deploy/entrypoint.sh` 同一套变量与检查：`SECRET_KEY` 必填（`DEBUG` 真值除外）、建临时 nginx 目录、
  `CLEANUP_INTERVAL_SECONDS` 校验后导出（由二进制起后台清理任务，不再有 shell 循环）、`WEBCLIENT_AUTO_INSTALL` / `WEBCLIENT_FORCE_UPDATE` 调 `install-web`、
  `HBBS_WS`/`HBBR_WS` 默认值、`INTERNAL_PROXY=1`、`render-nginx` 渲染同一份 `deploy/nginx.conf.template`、`nginx -t` 后启动、
  `BIND_ADDR=127.0.0.1:${API_PORT}` 并 `exec /app/rustdesk-api`。没有 `migrate` / `createcachetable`：表结构首次连接自动建立，限流计数在进程内。
- 冒烟（`docker-rust.yml`）：`/api/health`、`/console/`、`/web/` 302、`/web/rd-config.js` 401、`/api/webclient/auth` 401、`/ws/id` 的 Origin 校验（403/401/403）、webroot 无 world-writable。
- 本地实测（`_dev/docker_smoke.sh`）：`docker build -f rust/Dockerfile -t rustdesk-api-rust:local .` 成功（三阶段全跑通），`docker run -e SECRET_KEY=… -p 21180:21114` 后日志依次为「installing web client … /app/webroot/web」「nginx: configuration file … test is successful」「nginx on 0.0.0.0:21114, rustdesk-api on 127.0.0.1:21115」「rustdesk-api 2.0 listening on http://127.0.0.1:21115」。
  实测项：`/api/health` 200（`cache_backend=memory`）、`/console/` 200 且带 csrftoken、`/web/` 302 → `/console/?next=/web/`、`/web/rd-config.js` 401、`/api/webclient/auth` 401、`/api/login-options` 200 `[]`、`/ws/id` 带坏 Origin 或无 Origin 均 403、`/api/console/setup` 返回 `needs_setup=true`；容器内 `/app/webroot/web/index.html` 属主 app:app、webroot 无 world-writable 文件（count=0）、`/app/db/db.sqlite3`（WAL）已建。
- `rust/deploy/entrypoint.sh` 在 Windows 上另做过桩模拟（`_dev/entrytest.sh`，把 `/app` 换成本地目录、nginx 与二进制换成记录参数的桩）：首次启动调用序列 `install-web → render-nginx → nginx -t → nginx → exec`，exec 时环境为 `BIND_ADDR=127.0.0.1:$API_PORT`、`STATIC_ROOT=/app/static`、`WEBCLIENT_ROOT=$WEBROOT/web`、`INTERNAL_PROXY=1`、`CLEANUP_INTERVAL_SECONDS` 透传、`HBBS_WS/HBBR_WS` 默认值；已存在 `web/index.html` 跳过安装、`WEBCLIENT_FORCE_UPDATE=1` 追加 `--force`、`WEBCLIENT_AUTO_INSTALL=0` 不安装、缺 `SECRET_KEY` 与非法 `CLEANUP_INTERVAL_SECONDS` 退出 1、`DEBUG=1` 允许无密钥。
- Linux 独立包（tar.gz）未在本机运行（Windows 主机），由 `standalone-rust.yml` 的 ubuntu 任务在 CI 首次验证；打包逻辑与 Windows 共用同一份 `package.py`。

### 12.3 工作流

| 文件 | 作用 |
| --- | --- |
| `.github/workflows/standalone-rust.yml` | 标签/手动触发；ubuntu-22.04 与 windows-2022 构建 `-rust` 独立包、跑 `cargo test`、对打出的目录做与 Python 版相同的冒烟，标签构建时附到 Release |
| `.github/workflows/docker-rust.yml` | 构建 `rust/Dockerfile` 并用 `rustdesk-api:ci-smoke-rust` 跑与 `docker.yml` 相同的运行时冒烟 |

### 12.4 无感切换

- 复用原 `data/`（`db/db.sqlite3` 与 Python 迁移后的库结构兼容，Rust 只在缺表时补建自己的 `rustdesk_session` 等表）、`secrets/`、`.env`；
  端口、`/api/*`、`/console/*`、`/web/*` 行为与 Python 版逐条比对一致（第 11.2 节）。
- 切换前运行一次 `rustdesk-api migrate-legacy`（见第 14 节）：备份数据库、把 `django_session` 里的控制台会话迁到 `rustdesk_session`、删除 `django_*` / `auth_*` / `api_userprofile_groups` / `api_userprofile_user_permissions` 等遗留表。`rustdesk_cache` 保留：Rust 版默认缓存后端就是与 Django DatabaseCache 同表同格式的 `rustdesk_cache`（见第 15 节）。迁移后已登录的浏览器会话继续可用，无需重新登录。
- 其余需要用户感知的差异：`/api/health` 的 `cache_backend` 默认 `db`（`CACHE_BACKEND=locmem` 时为 `locmem`），与 Python 一致，无此差异（早期实现曾为 `memory`，见 §13.4）。

---

## 13. 一致性核查（Rust vs Python 参考实现）

> §13.1–§13.3、§13.5、§13.9 中的 `cache_backend=memory`、测试条数、内存分页等早期数据已过时；当前状态以 §13.4、§13.10、§16、§20 为准。

核查方式：逐条对照 Python 参考实现的响应，并用 `tests/local/dual_run.py` 对同一请求做双跑 diff。

### 13.1 安全与协议层

- 新增 `src/security.rs` 全局中间件：`ALLOWED_HOSTS` 校验（400 HTML，对齐 Django DisallowedHost）、`SECURE_SSL_REDIRECT`（`/api/health` 例外）、`X-Content-Type-Options`/`Referrer-Policy`/`X-Frame-Options`、`/console/` 与 `/web/` 的 CSP、HTTPS 下 HSTS。
- `/api/audit/{kind}` 只接受 conn/file/alarm 三值（未知 404），`/api/audit` 仅 PUT（其他方法 405 JSON）。
- 登录限流 key 统一 `username.trim().to_lowercase()`；`X-Forwarded-For` 命中项必须是合法 IP；`LOGIN_MAX_ATTEMPTS<=0` 时不限流。
- `.env` 优先级：`<base>/.env` 先于 `<DATA_DIR>/.env`；整数环境变量允许下划线。
- `/api/user_action?action=logout` 补 CSRF 校验；`/api/sysinfo` 限流 429 的正文/Content-Type 对齐；纯文本响应不再带 `charset`。
- 查询参数重复键取最后一个（Django `QueryDict.get`）；`console` 关键字过滤改为 ASCII 小写（SQLite LIKE 语义）；系统设置加密失败返回 500 而不是静默空串。
- 双跑新增 13 条安全用例（含 Host 注入、未知 audit kind、CSRF 缺失等）。

### 13.2 会话、并发、输入边界

- 会话新增密码指纹 `auth_hash`：改密/管理员重置密码后其它控制台会话立即失效，当前会话在改密事务内轮换 `sessionid`+`csrftoken`；旧库自动 `ALTER TABLE` 补列（旧会话需重登）。
- 旧版注册补上「密码与用户名相似」校验（Django `validate_password` 的 UserAttributeSimilarityValidator）；密码校验细节对齐：常见密码表先 `lower().trim()`、数字判定用 Unicode `is_numeric`、相似度按 Unicode 非字母数字切分。
- 并发写改 upsert：`issue_token`、`add_tag`、`ab_peers` 联系人都用 `INSERT ... ON CONFLICT DO UPDATE`；地址簿/联系人/标签/成员多表写包进显式事务并在失败时返回 500（不再吞错）。
- 空库（0 字节文件或无业务表）也会建表；独立包主机名在无 `/proc` 时回退 `hostname`；非法 `CLEANUP_INTERVAL_SECONDS` 回落到默认值。
- 双跑新增回归断言：`POST /api/audit` → 405 JSON、改密后其它会话 401 而当前会话 200、旧版注册相似密码被拒。

### 13.3 回归、验签与边界

以下低/中危项已修：

- Host 校验对齐 Django `host_validation_re`：只接受 `[a-z0-9.-]+` 或方括号 IPv6 加可选数字端口，空主机、非数字端口、非法字符一律 400；`ALLOWED_HOSTS` 仍只支持精确、`*`、`.suffix`（Django `is_same_domain` 语义）。
- 安全头：`DEBUG=0` 时所有响应加 `Cross-Origin-Opener-Policy: same-origin`；301 HTTPS 跳转也带 nosniff/Referrer-Policy；`/api/health` 的 SSL 跳转豁免改为精确匹配。
- 禁用账号的既有控制台会话返回 401「未登录」（对齐 Django ModelBackend 匿名语义），登录接口仍返回 400「账号已被禁用」。
- 限流计数改固定窗口（只在键首次写入或过期时设 TTL，不再每次失败续期）；分页参数接受下划线分隔与超大整数（饱和后落到空页）。
- 旧版登出同时下发过期 `sessionid` Cookie；改密/管理员重置密码时清理 token 与会话的 SQL 失败改为 500，不再吞错后提交。
- OIDC：JWKS 公钥校验 `n` 至少 2048 位、`e` 为 ≥3 的奇数且小于 `n`；HTTP ≥400 的错误正文最多读 1024 字节；重定向最多 10 次；字符串形式的时间戳不再接受小数；SSRF 排除段补全（192.88.99.0/24、2001::/32、2001:10::/28、2001:20::/28、2001:2::/48、64:ff9b::/96、100::/64）。

### 13.4 已知限制（有意保留）

- 控制台列表接口（用户、设备、地址簿/联系人/标签、分组、连接/文件日志）原先在 Rust 侧为全表读取后在内存中过滤分页；2027-01-02 已在 §16.3 下推为 SQL `WHERE` + `COUNT` + `LIMIT/OFFSET`（结果与 Python 一致，响应形态未变）。
- 控制台写路径的 34 处吞错已改为失败返回 500（`must!` 宏），仅 `bind_device_force` 这类尽力而为的内部辅助保留日志；客户端 API（`api_client.rs`）与旧版地址簿（`api_ab.rs`）里仍有少量 `let _ =`（Python 侧对应路径异常时为 500，Rust 为优雅降级）。
- `/api/health` 的 `cache_backend` 已与 Python 对齐（默认 `db`，`CACHE_BACKEND=locmem` 时为 `locmem`）。
- 压测与并发见 §13.11（已完成）；列表查询已在 §16.3 下推为 SQL 过滤/分页。

### 13.5 验证结论

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked`（20 passed）全部通过。
- `tests/local/dual_run.py`：匿名接口、控制台会话、负向流程、CRUD、安全头、回归共 100+ 条比对，唯一差异是已知的 `/api/health` `cache_backend`（`memory` vs `db`）。

### 13.6 差分模糊测试（1574 条用例）

用本地 `_dev/fuzz_diff.py`（同一批请求分别打给 Rust 与 Python 参考服务，逐条比对状态码、Content-Type、Location、正文）跑了 1574 条用例，最终结果：

- `EQUAL 1302` / `EQUAL_HTML 190`（HTML 只比状态码）/ `STATUS 24` / `BODY 4`，无 5xx、无 Content-Type 差异、无 Location 差异。
- 已修复的真实偏差：`/console` 缺尾斜杠改 301；JSON 请求体只在真正为空时按 `{}` 处理，纯空白与非法 UTF-8 都判 400（不再宽松解码）；分页/查询参数按 Python `int()` 规则解析（数字间下划线、超大整数饱和）；控制台 HTML 入口（`/console/`、`/web-login`、`/web/*`、`/static/*`）的非安全方法补 CSRF 校验；重复 `X-CSRFToken` 头按逗号合并、重复 Cookie 后值覆盖前值；控制台字符串字段（显示名/邮箱/地址簿名称、备注、规则）收到非字符串值返回 400「参数错误」而不是静默字符串化落库；`/api/sysinfo` 落库文本按 Python `str()`/`repr()` 形态（`['x']`、`{'a': 1}`、`0` → 空串）。
- 发现的差异：不提供 `/admin/*`（保留）；路径归一化（`//api/health`、`/api/health%2f`、`..` 穿越）Rust 404、Python 400；`/api/console/users/<非数字>`（Django `int` 路由 404，Rust 401/404）；`keyword=%00`（SQLite LIKE 遇 NUL 截断）；超大整数 JSON（超出 i64/u64 的整数，如 `/api/heartbeat` 的 `id: 999…`）Rust 判非法 JSON 400、Python 接受。后四项已在 13.9 对齐；其余由「Python 宽松解析 / 缺类型校验」造成的差异（见下条）已修复，详见 13.8。
- 错误页文案：Host 不允许的 400 页与 HTML 入口 CSRF 失败的 403 页改用本实现自己的中文页面，状态码与响应头不变；`rust/src` 内不再出现原框架名称（密码哈希 `pbkdf2_sha256` 格式与常见密码表属于数据兼容，保留）。
- 「Python 在非字符串/非法日期/超大页码输入上返回 500（54 例）」与「极端 JSON（`NaN`/`Infinity`/深嵌套/lone surrogate）Python 接受」属于 Python 侧的宽松解析与缺类型校验，已一并收口（13.8）。

### 13.7 差分测试结论

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked`（22 passed）通过。
- `tests/local/dual_run.py`：唯一差异仍是 `/api/health` 的 `cache_backend`。

### 13.8 Python 侧输入类型校验收口

Python 在非字符串/非法日期/超大页码等畸形输入上曾返回 500（54 例，Rust 返回 400 或按自身语义处理），对极端 JSON 也较 Rust 宽松。已对 Python 侧补齐同等严格的输入校验：

- 新增 `api/jsonutil.py`：`loads()` 拒绝非标准常量（`NaN`/`Infinity`）、非有限浮点（`1e999`）、lone surrogate、深度 >128 的嵌套与非法 UTF-8；`parse_object()` 要求顶层为对象；`as_text()` 对齐 Rust `or_empty` 的文本化规则；`py_int()` 对齐 bool / 浮点截断 / 字符串 `int()`（含下划线、i64 饱和）。
- `api/console_api.py`：`_json_body` 改走 `jsonutil.parse_object`；新增 `_strict_text`（真值非字符串 → 400「参数错误」）、`_rule_value`（`py_int` 后 clamp 0..3）、`_log_bound`（`parse_datetime`/`parse_date`，非法日期忽略该过滤条件，等价 Rust `parse_query_date`）；`_page_params` 的 `current` 上限 1e9；登录/改密/个人资料/用户/地址簿/标签/分组/设备归属/端点（peer）字段统一经 `as_text`/`_strict_text`/`py_int` 转换；DELETE 的 `ids`/`names` 非数组按空数组处理。
- `api/views_api.py`：`login`、旧版地址簿、`heartbeat`、`audit-note` 用 `jsonutil.loads` 区分「非法 JSON」（400 文案）与「非对象」；`sysinfo`/`audit` 用 `parse_object`，解析失败回 `ID_NOT_FOUND` / 400「数据格式错误」。
- `api/views_pro.py`：`/api/peers/online`、`/api/oidc/auth` 同样改用严格解析。

复跑 `_dev/agent3/fuzz_diff.py`（1574 条）：

- `EQUAL 1367`（+65）/ `EQUAL_HTML 190` / `STATUS 16` / `BODY 1`；**Python 5xx 清零（原 54 例）**，无 Content-Type 与 Location 差异。
- 剩余 17 条均为已声明的有意差异：`/admin/*` 3 条、路径归一化 10 条、`PUT /api/console/users/<非数字>`（Django `int` 路由 404 vs Rust 401）2 条、`keyword=%00` 1 条、超大整数 JSON（`/api/heartbeat` 的 `id: 999…`：Python 200 vs Rust 400）1 条。其中除 `/admin/*` 外均在 13.9 消除。
- 注册用户名 lone surrogate 的文案差异随严格解析消除；`NaN`/`Infinity`/深嵌套/lone surrogate 现为两侧同时拒绝，仅超大整数一项仍见上。
- `ruff check api/`、`manage.py check`、`tests/local/dual_run.py`、`_dev/agent3/full_suite.py` 回归通过。

### 13.9 剩余差异

剩余 17 条差异逐条排查后，除「不提供 `/admin/*`」（Django admin 不移植，Rust 404）外全部对齐，1574 条差分用例仅余 `/admin` 两条与已知的 `cache_backend` 差异。

| 差异 | 根因 | 处理 |
| --- | --- | --- |
| `GET //api/health` 404 vs 200 | WSGI 服务器（dev server 的 `http.server.parse_request` 与 waitress 3.0.2）把路径开头的多个 `/` 折叠成一个 | Rust 在路由前做同样的折叠（`security::normalize_path`），只在请求最前面生效，`/api//health` 仍 404 |
| `GET /api/health%2f` 404 vs 200 | WSGI 在路由前对整个 `PATH_INFO` 做百分号解码，`%2F` 变成分隔符切出新路径段 | 归一化时把 `%2F`/`%2f` 解成 `/`，其余转义保持原样交给 `Path` 提取器 |
| `/static/../.env`、`/web/..%2f..%2f.env` 等 6 条 404 vs 400 | Django `static.serve` 先 `posixpath.normpath` 再 `safe_join`，逃出 `document_root` 抛 `SuspiciousFileOperation` → 400 页（Windows 上 `\` 也是分隔符） | `web::resolve_static` 复刻「normpath → 逐段归一化 → 越界即 400」，并用 `canonicalize` 再兜一层符号链接越界；越界回 400 HTML 页，根内不存在/目录仍旧 404 |
| `keyword=%00` 返回空 vs 命中全部 | SQLite 把 `LIKE` 模式当 C 字符串，遇 NUL 截断：`'%\0%'` 退化成 `'%'`，`'%a\0z%'` 退化成 `'%a'`（后缀匹配） | 新增 `console_api::like_pat`：无 NUL 走 ASCII 不区分大小写子串匹配（对齐 SQLite `LIKE` 只折叠 ASCII）；有 NUL 按 Django 转义规则还原字面量、截断后改为后缀匹配；5 处 keyword 过滤（用户、设备、地址簿端点、连接日志、文件日志）统一改用它，拼串匹配改为逐字段 |
| `PUT /api/console/users/<非数字>` 匿名 404 vs 401（2 条） | Django `<int:pk>` 路由不匹配 → 404，先于登录校验 | `user_detail` 在取上下文和鉴权之前先校验 `uid` 只含 ASCII 数字；超长数字串仍按 404/401 原顺序 |
| `/api/heartbeat` 400 位整数 `id`：Python 200 vs Rust 400 | serde_json 把装不进 `i64`/`u64` 的整数字面量降级成 `f64`，只有量级溢出 `f64`（如 400 位）才报 `number out of range` | Python `api/jsonutil.py` 新增 `_parse_int`：整数字面量换算成 `f64` 溢出才判非法，与 serde_json 判据一致；`i64/u64` 之外但 f64 可表示的整数两侧都接受 |

实现要点：

- 路径归一化必须发生在路由匹配之前。axum 的 `Router::layer` 中间件在匹配之后才执行，在里面改 URI 无效；改用 tower 的 `MapRequestLayer` 包在 Router 外层（`main.rs` 的 `tower::util::MapRequestLayer::new(security::normalize_request_uri).layer(build_router(state))`），`Cargo.toml` 因此显式声明 `tower = { version = "0.5", features = ["util"] }`（原本已是 axum 的传递依赖）。
- 新增单测（`cargo test --locked` 31 passed）：`security::normalize_path` / `normalize_request_uri`、`web::posix_normpath` / `web::resolve_static`（文件、目录、越界、反斜杠跨平台差异）、`console_api::like_pat`（NUL 截断、转义、空关键字）。
- `/static/*`、`/web/*` 的越界现在回 400；`/web/../api/health` 这类逃出 `document_root` 但恰好在别处存在的路径行为与 Django 一致（匿名先 302 到登录页）。

复跑结果（`_dev/agent3/fuzz_diff.py`，1574 条）：`EQUAL 1369` / `EQUAL_HTML 201` / `STATUS 2` / `BODY 2`，diff 4 条：

- `GET /admin/`（302 vs 404）与 `GET /admin`（301 vs 404）：有意保留，Rust 不提供 Django admin。
- `GET //api/health`、`GET /api/health%2f`：状态码与正文结构已一致，仅 `/api/health` 本身的 `cache_backend` 不同（Python `db`、Rust `memory`，已声明的实现差异）。

其它回归：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked`（31 passed）、`cargo build` 通过；`ruff check .` 与 `ruff format --check api` 通过；`tests/local/dual_run.py` 仍只有 `cache_backend` 一条差异；`_dev/agent3/full_suite.py` 两侧探针同为 26 FAIL（同一批前置条件项）、控制台冒烟两侧 0 fails；`tests/local/standalone_rust.py` 28 项全 PASS；已重新打包 `rust/dist/rustdesk-api-server-1.2.6-windows-x64-rust.zip`（14,126,477 字节，SHA-256 `7c10af2243c9367255f2227fd62ab3971b4f072e9c3a073060acd6416e5688a2`）。

### 13.10 闭环：共享 DB 缓存、`/admin` 与 OIDC 真实登录

**1. 缓存后端与 Django `DatabaseCache` 同表同格式（`rust/src/cache.rs`）**

- 默认 `CACHE_BACKEND=db`：新建/复用 `rustdesk_cache` 表，键 `:1:{raw}`、值 `base64(pickle)`（Rust 写 protocol 2，Django 读 protocol 5 都能解析；单测覆盖 Python 样本）、`expires` 为本地朴素时间（`USE_TZ=False`，注意不能把本地时间当 UTC）、`MAX_ENTRIES=5000` 与 cull 频率 3、`incr` 用 `BEGIN IMMEDIATE` 事务保证原子性。
- `CACHE_BACKEND=locmem/local/memory` 用进程内实现；`CACHE_URL=redis://…` 时 Rust 启动即报错（不支持 Redis），提示改用 db/locmem。
- `rust/src/throttle.rs` 的缓存键改为 sha1，与 `api/throttle.py` 的 `login:fail:<sha1>`、`rate:<sha1>` 完全一致：限流计数在两种后端之间互通，切实现不清零；rate 分桶改用真实 UTC 秒 `/ window`（原来把本地时间当 UTC，差 8 小时）。同时把 `sysinfo/heartbeat/audit` 的限流窗口统一为 60 秒，对齐 `views_api.py` 的 `_rate_limited(..., window=60)`。
- `/api/health` 的 `cache_backend` 改为实际值（`db` / `locmem`）；OIDC discovery/JWKS 缓存与 `console:latest-release` 改存 JSON 值（pickle dict/list），与 Python 缓存互相可读。
- `migrate-legacy` 不再把 `rustdesk_cache` 当遗留表删除（Rust 继续使用同一张表）。
- 验证：`tests/local/dual_run.py` 差异 0（`cache_backend` 两侧都是 `db`）；`_dev/agent3/fuzz_diff.py` 1574 条全部 `EQUAL/EQUAL_HTML`、差异 0；两侧 `rustdesk_cache` 键集合一致且 Python 能读 Rust 写入的值；`cargo test --locked` 34 passed。

**2. `/admin` 路由对齐**

- `GET /admin` → 301 `/admin/`；`GET /admin/` → 302 `/admin/login/?next=/admin/`；`GET /admin/login/` → 302 `/console/`（Django admin 界面不移植，统一落到控制台）。

**3. OIDC 真实登录闭环**

用本地 mock IdP（`_dev/mock_oidc.py`，RSA 2048 + RS256，提供 discovery / authorize / token(PKCE S256) / jwks / userinfo 与 `/__control` 故障注入）对两侧跑 `_dev/oidc_e2e.py`：23 个场景、51 个观测，状态码 / Content-Type / 正文 / 重定向全部一致。

- 控制台：`login-options` → `GET /api/oidc/console/auth?op=mock`（302 到 IdP，带 `oidc_console_state` Cookie）→ IdP `authorize`（302 回 callback）→ `GET /api/oidc/callback`（302 `/console/` + 新会话）→ `/api/console/me` 200，自动建号 `oidcuser` 并写入 `display_name`/`email`；`next=/web/` 时回 302 `/web/`。
- 客户端：`POST /api/oidc/auth` → `{code,url}`（`response_type` / `code_challenge` / `nonce=state` 参数齐全）→ `authorize` → `callback` 200「登录成功」→ `GET /api/oidc/auth-query` 200 返回 `access_token` 与 `user`；重复查询 / 错误设备 id 返回 `No authed oidc is found`。
- 负向：IdP `error=access_denied`、未知 state、缺 code、Cookie 不匹配、`bad_sig` / `wrong_nonce` / `wrong_aud` / `expired` / `wrong_iss` / `no_sub` / `no_exp` / `no_kid` / `no_jwks_uri`，两侧错误文案逐字一致。
- 真实登录流程中发现并修复两个 Rust 缺陷：① `verify_id_token` 用 `now().and_utc().timestamp()` 把 UTC+8 本地时间当 UTC 比较 `exp`，所有 ID Token 都被判「已过期」，改为 `chrono::Utc::now().timestamp()`；② OIDC 的 302 响应缺 `Content-Type: text/html; charset=utf-8`（Django `HttpResponseRedirect` 默认带头），`redirect_to` 已补。
- 注意：issuer 为 `http://127.0.0.1` 时两侧都要求 `DEBUG=1`（`oidc.validate_url` 规则）；客户端第三方登录还需要 `OIDC_CLIENT_FLOW=1`。
- 已知差异（保留）：`/web/` 缺文件时 Python 返回 Django 404 HTML 页（`DEBUG=1` 为调试页、`DEBUG=0` 为默认 404 页），Rust 返回 `text/plain` 的 `Not Found`；状态码一致。

**4. `HTTPS=1` 与 `X-Forwarded-Proto` 语义对齐（`request.is_secure()`）**

- Python 生产版跑 gunicorn：`request.is_secure()` 只由 `X-Forwarded-Proto: https` 决定（gunicorn 信任 127.0.0.1 代理并按该头设置 `wsgi.url_scheme`；`BEHIND_PROXY=1` 时 Django 也直接读这个头）。`HTTPS=1` 只是部署开关，决定 `SECURE_SSL_REDIRECT` / 安全 Cookie / HSTS 的默认值，并不代表每条请求都是 https；所以生产环境若收到没有 https 转发头的明文请求，会 301 跳 https（`/api/health` 豁免）。
- Rust 之前把 `cfg.https` 也算进“每条请求安全”，明文请求在 `HTTPS=1` 下会直接 200。已修 `rust/src/security.rs`（`secure = (behind_proxy || internal_proxy) && forwarded_https`，HSTS 仍为 `cfg.https || secure`）与 `rust/src/req.rs` 的 `request.scheme`（`absolute_root` / `is_secure` 同一规则）。新增单测 `secure_request_requires_trusted_proxy_and_https_proto`。
- 实测（debug 二进制，`HTTPS=1 BEHIND_PROXY=1`）：`/console/` 无 XFP → 301 `https://127.0.0.1:21183/console/`；`X-Forwarded-Proto: http` → 301；`https` → 200 且 `Strict-Transport-Security: max-age=31536000; includeSubDomains; preload`；`/api/health` 无 XFP → 200 + HSTS（不跳转）。与本机 Django（进程内 Client：XFP=https → 200，XFP=http/缺失 → 301）一致。
- 对照环境注意：`manage.py runserver`（wsgiref）会把进程环境变量 `HTTPS=1` 复制进 CGI environ，`guess_scheme()` 因此把每条请求当 https（`is_secure()` 恒真）；waitress 3.x 默认清掉不可信的 `X-Forwarded-Proto` 头。两者都不代表生产 gunicorn 的行为。

### 13.11 闭环验证：并发/性能、控制台端到端、Linux 与容器

**1. 并发与性能（`_dev/perf_probe.py`，2000 台设备，8 线程 20 秒/项，两侧同机同库副本）**

| 场景 | Python rps / p95(ms) | Rust rps / p95(ms) |
| --- | --- | --- |
| `/api/health` | 252.8 / 91.7 | 2838.0 / 16.6 |
| `/api/console/devices` | 239.4 / 76.7 | 526.8 / 35.5 |
| `/api/console/devices?keyword=` | 256.9 / 68.4 | 606.8 / 36.5 |
| `/api/console/users` | 312.9 / 53.5 | 2382.6 / 7.1 |
| `/api/console/me` | 505.8 / 38.2 | 2264.5 / 16.3 |
| `/api/console/stats` | 226.1 / 62.8 | 567.8 / 33.8 |
| `/api/users`（客户端） | 363.1 / 49.5 | 2654.2 / 7.7 |
| `/api/currentUser`（客户端） | 413.8 / 26.2 | 1916.2 / 14.9 |

- 两侧错误数均为 0。设备列表因 Rust 采用内存过滤分页（§16.3 之前的数据），优势最小（约 2.2×）。
- `/api/health` 最初只有 43.5 rps：DB 缓存的独立连接没有设 `WAL` + `synchronous=NORMAL`，每次写都 fsync；补上后并把 `db_set` 改成单条 UPSERT（保留 MAX_ENTRIES 裁剪），恢复到 2838 rps。这是共享 DB 缓存引入后唯一的性能回退，已修复。
- 并发写：50 个并发 `POST /api/console/addressbooks`（唯一名）→ Rust 50×200；Python 3×200 + 47×500（`sqlite3.OperationalError: database is locked`，Django 返回 500 页面）。100 并发 `POST /api/heartbeat` 同一设备两侧均 100×200。
- 并发限流（同一用户名 40 个并发错误登录）：Python 33×400 + 7×429，Rust 21×400 + 19×429。限流检查在 PBKDF2 校验之前，并发请求会同时通过检查，两侧都无法避免；最终都锁定，Rust 的计数在并发下更可靠（Python 的 DB 缓存并发 `incr` 失败会被 throttle 的 except 吞掉）。**这是唯一一处数量级上的行为差（同一个限流阈值，并发竞争时放行数不同）。**

**2. 控制台端到端（Playwright，`e2e/console_e2e.js` 24 步）**

- Rust 后端 24/24 通过；Python 后端同样 24/24。脚本原来点「个人设置」菜单，前端已改名为「设置」，是 e2e 脚本过期，已同步修正。

**3. Linux（WSL Ubuntu-24.04）**

- `cargo test --locked` 34 passed；`cargo build --release --locked --features standalone` 成功。
- Linux 独立二进制以 `env -i`（无任何环境变量、无 Python）启动：`/api/health` 200（cache_backend db）、`/console/` 200、`/web/` 302、setup 流程首次初始化成功、`data/setup_token` 44 字节、`secrets/secret_key` 与 `encryption_key` 权限 600。

**4. 容器（`docker build -f rust/Dockerfile -t rustdesk-api-rust:local .`）**

- 构建成功；冒烟（`_dev/docker_smoke.sh`）：health 200（cache_backend db）、`/console/` 200、`/web/` 302、`/web/rd-config.js` 401、`/api/webclient/auth` 401、`/ws/id` 403、跨源 Origin 403、webroot 无 world-writable。
- 容器内完整流程（`_dev/container_e2e.py`）：GET setup → POST setup 建管理员 → 登录 → `/web/` 与 `/web/index.html` 200 → `/web/rd-config.js` 200（application/javascript）→ `/api/webclient/auth` 204 → settings/stats 200。

**5. 回归**

- `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings`、`cargo test --locked`（34）、`cargo build` 通过。
- `tests/local/dual_run.py` 差异 0；`_dev/agent3/fuzz_diff.py` 1574 条全部 EQUAL/EQUAL_HTML。
- 结论：除 §13.4 / §13.10 列出的有意差异（Django admin 不移植、JSON 序列化风格、会话表名、并发限流放行数）外，Rust 后端在 SQLite 场景下可完全替代 Python 版上线；MySQL/PostgreSQL 与 Redis 缓存不支持，需沿用 SQLite + DB/locmem 缓存。

---
## 14. 遗留表清理与控制台会话迁移（`migrate-legacy`）

Rust 版不再创建 Django 的遗留表：`rust/schema_v1.sql` 删去 `api_userprofile_groups`、`api_userprofile_user_permissions`、`django_session`（及各自索引），代码里对前两张表的清理语句一并删除。全新库只建 19 张 `api_*` 业务表，加运行时表 `rustdesk_session` 与 `rustdesk_cache`（共 21 张）。

从 Python 版切换过来的库，用子命令把遗留表迁走：

```bash
rustdesk-api migrate-legacy [--db PATH] [--dry-run] [--no-backup] [--keep-sessions]
```

| 参数 | 说明 |
| --- | --- |
| （无） | 默认使用 `DATA_DIR/db/db.sqlite3`（先 `VACUUM INTO` 备份为 `db.sqlite3.bak-YYYYmmdd-HHMMSS`，再迁移会话、删遗留表） |
| `--db PATH` | 指定库文件 |
| `--dry-run` | 只列出将删除的表与待检查的会话数，不改库 |
| `--no-backup` | 不备份 |
| `--keep-sessions` | 只删遗留表，不迁移 `django_session` |

行为：

- 遗留表清单 `LEGACY_TABLES`：`django_session`、`django_migrations`、`django_admin_log`、`django_content_type`、`auth_permission`、`auth_group`、`auth_group_permissions`、`auth_user`、`auth_user_groups`、`auth_user_user_permissions`、`api_userprofile_groups`、`api_userprofile_user_permissions`（存在哪张删哪张）；`rustdesk_cache` 不在清单内，Rust 版继续使用它。
- 会话迁移：`django_session.session_data` 是 `[.]base64url(zlib?(JSON)):时间戳:签名`（前缀 `.` 表示 zlib 压缩）。解出 JSON 后取 `_auth_user_id`（必须是启用状态的用户）、`_csrf_token` 与 `expire_date`，按 `(session_key, user_id, csrf_token, expire_date, auth_hash)` 写入 `rustdesk_session`；`auth_hash` 为当前密码指纹，改密后自动失效。过期、用户不存在/已禁用、数据无法解析的会话跳过。
- 迁移后首次 GET 任意控制台接口或 `/console/` 时，响应的 `Set-Cookie` 会把 `csrftoken` 对齐成会话里的令牌（原 Python 版的 Cookie 是掩码令牌），随后的写请求即可通过 CSRF 校验。
- 服务启动时若还检测到遗留表，会在日志里提示「可运行 `rustdesk-api migrate-legacy` 清理（不影响当前运行）」，不会自动改库。
- 独立包（`--features standalone`）同样支持该子命令。

验证（`_dev/migrate_e2e.py`）：拿一个真实 Django 库（20 张 `api_*` + 10 张遗留表）执行迁移，控制台会话 1 条迁 1 条，遗留表 10 张全部删除，备份文件生成；用 Django 的 `sessionid` 直接 `GET /api/console/me` 返回 200（admin），响应的 `Set-Cookie: csrftoken=<会话令牌>` 对齐，带该令牌的 `PATCH /api/console/me` 通过 CSRF 校验；迁移后启动日志不再出现遗留表提示。单元测试 4 条（解码、迁移+删表、dry-run 不改库、跳过过期/未知会话），全量 `cargo test` 26 passed。

## 15. 线上真实数据迁移实测（Rust 版首次实跑）

2027-01-01 把线上 Python 版（`ghcr.io/yunxilyf/rustdesk-api:1.2.6`，`rustdeskapi.yunxi6.top`）的数据冷备复制到本机，跑了一遍 Rust 容器，确认能起来、能读真实数据、能写：

- 备份：容器内 `sqlite3` online backup → 下载 `db.sqlite3`（2.2 MB）、`/opt/rustdesk-api/.env`、`webroot/web`（24 MB）。**线上只做了只读操作，未停服、未改库。**
- 线上库概况（迁移前 30 张表）：4 个用户（admin `yunxi666` + 3 个普通用户）、设备 45 行（最新 37 台，stats 在线 3）、地址簿 3 / peer 10、conn log 4581（今日 5）、file log 90、token 11、device group 1、django_session 95、rustdesk_cache 3075、oauthprovider 2（github）。
- 迁移（容器内 `rustdesk-api migrate-legacy --db /app/db/db.sqlite3`）：dry-run 列 9 张遗留表；实跑 `已备份数据库：/app/db/db.sqlite3.bak-20270101-213825`、`会话迁移：共 95 条，迁移 1 条，跳过 94 条（过期、用户不存在或数据无法解析）`、`已删除 9 张遗留表…`、`迁移完成。`。迁移后 21 张表（19 张 `api_*` + `rustdesk_session` + `rustdesk_cache`），`rustdesk_session` 1 行（user_id=1、expire_date=2027-01-08、auth_hash 非空）。
- 启动：`docker run` 挂载 `data/db`、`records`、`logs`、`webroot`，用线上同一份 `.env` 的本地覆盖版（`HTTPS=0`、`BEHIND_PROXY=0`、`ALLOWED_HOSTS=127.0.0.1,localhost`、`OIDC_REDIRECT_URI/API_SERVER` 指向本地端口；`SECRET_KEY`、`RUSTDESK_KEY` 等沿用线上值）。`/api/health` → `{"cache":"ok","cache_backend":"db","database":"ok","debug":false,"status":"ok","version":"v1.2.6"}`。
- 用迁移过来的 session 直接访问（不需重新登录）控制台：`/api/console/me` → `yunxi666`、`is_admin=true`；`users` total 4；`stats` → `devices{total:37,online:3}`、`users{total:4,active:4}`、`addressbooks{total:3,peers:10}`、`logs{conn_today:5,file_today:0}`；`devices` total 37、`addressbooks` total 3、`logs/conn` total 4581、`logs/file` total 90；`settings` → `allow_registration=false,is_admin=true,oidc=true`；`login-options` → github；`/web/` 200 且正文是线上 Flutter 客户端页面；`/api/console/setup` 已初始化（`needs_setup=false`）。
- 写路径：带 `csrftoken` Cookie + `X-CSRFToken` 头 `POST /api/console/addressbooks` → `{"ok":true,"guid":"f7cafbaf63627865f4b6e6e735e6c6fd"}`，列表 3→4，删除后回 3；缺 CSRF → 403。
- 匿名接口：`/api/sysinfo_ver` → `1`，`/api/login-options` → `[]`，`/api/audit/conn/active` → 401，`/console/` 200，`/web/` 302。与线上匿名只读结果一致（`/console/` 同为 782 字节）。
- 生产同配置（`HTTPS=1 BEHIND_PROXY=1`）容器：无 XFF 的 `/api/health` 返回全量（本机容器网关属内网地址）、`X-Forwarded-For: 8.8.8.8` 只回 `{"status":"ok"}`（与线上一致）；`X-Forwarded-Proto: https` 时 `/console/` 200 且带 CSP / HSTS preload 等头。修完上面的 HTTPS 语义后，缺少 `X-Forwarded-Proto: https` 的明文请求会与 Python 一样 301。
- 注意：**两个容器不能同时挂同一个 Windows 宿主目录里的 SQLite 文件**——第二个会报 `db pool: timed out waiting for connection: unable to open database file`；Linux 宿主没有这个问题（文件锁由宿主文件系统决定）。
- 未验证：线上用户的明文密码（看不到）→ 无法走真实登录表单；真实 OIDC 提供方（只验证了本地 mock IdP 闭环，见 §13.10）；生产外层反向代理链路（本机用直连容器模拟，`X-Forwarded-Proto` 用请求头模拟）。
- 实测脚本与产物都在 `_dev/prodrun/`（不入库）。
## 16. 性能与健壮性优化（2027-01-02）

依据一次针对 Python / Rust 双后端的只读审查，按以下顺序修复（Python 侧只同步了 2 处：health 读缓存优先、新增索引迁移 0032）。

### 16.1 索引（两侧同步）
- Rust `rust/schema_v1.sql` 与 `db.rs::ensure_v2_tables` 补齐 6 个 Python 迁移里已有、Rust 缺失的索引：`idx_conn_rid_start(rid,conn_start)`、`idx_conn_start(conn_start)`、`idx_file_user_time(user_id,logged_at)`、`idx_device_rid_uuid(rid,uuid)`、`idx_token_rid_uuid(rid,uuid)`、`idx_user_oauth_user_op(user_id,op)`；另加 `idx_device_rid_update_time(api_rustdesdevice(rid,update_time,id))` 支撑「每台设备最新一行」子查询。
- Python：`api/models_work.py` 的 `RustDesDevice.Meta.indexes` 加同名索引 + 迁移 `api/migrations/0032_device_rid_update_index.py`。

### 16.2 把同步 SQLite 移出异步线程（H1）
- `util::blocking()`（`spawn_blocking`）包装：`console_api.rs` 26 个、`api_client.rs` 19 个、`api_ab.rs` 19 个处理器改为「async 薄壳 + `xxx_sync(state, ctx, …)`」。处理器不再在 tokio 工作线程上直接跑 rusqlite。
- 未转换：`console_api::console_version`（需 await 拉 GitHub release）与 `api_oidc.rs` 4 个处理器（需 await 访问 IdP），它们内部的少量同步查询保持原样。

### 16.3 列表过滤/分页下推 SQL（H2）
- 控制台 users / devices / addressbooks / groups / ab_peers / conn_logs / file_logs / stats 全部改为 SQL `WHERE … ORDER BY … LIMIT/OFFSET` + `COUNT(*)`，不再全表读入后在 Rust 里过滤。
- `visible_rids`、`accessible_ab_rows`、`device_info_map(rids=Some)`、`group_members` 的 peer 查询都加了 `IN (…)` 限制。
- 关键字 LIKE 沿用 Python `icontains` 语义（SQLite LIKE 只折叠 ASCII）。

### 16.4 消除 N+1（H4）
- `JsonCache` 批量预取用户名 / 各地址簿联系人计数 / 各分组设备计数 / 每用户设备计数，`user_json`、`ab_json`、`group_json` 走缓存版本（传 `None` 时保留单条查询）。

### 16.5 写事务与写放大（H5）
- `legacy_to_ab`：先只读判断是否真有旧版数据（无则直接返回，不再每次 `/api/ab` GET 都开写事务）；有则标签+联系人在一个事务里搬。
- `ab_legacy_impl` 的 PUT：先删后插的整份覆盖放进事务。
- `group_members` POST/DELETE：成员批量增删放进事务。

### 16.6 缓存与 health（H6 / M3）
- health 先读 `health:ping` 缓存，未命中才写并回读，正常情况不再每次 `SELECT 1`。
- `Cache::Db` 的 `COUNT(*)` 清理改为每 32 次写入检查一次（`writes` 原子计数）；内存缓存插入时按过期时间淘汰，不再无上限增长。

### 16.7 健壮性（M1 / M2 / M4 / M5）
- 控制台每个请求不再重复查会话：`csrf_guard` 的结果直接传给 `attach_csrf` 与 `login_guard`。
- 限流 fail-closed：`Cache::get_checked` / `state.cache_get_int_checked` 区分「没有键」与「缓存读失败」，`throttle::blocked/ip_blocked/too_many` 读失败时按已限流处理（对齐 `api/throttle.py` 的 try/except → True）。
- 请求体上限 10MB（对齐 Django `DATA_UPLOAD_MAX_MEMORY_SIZE`）：`security::guard` 对 Content-Length 超限的 POST/PUT/PATCH/DELETE 直接 400，`req::into_ctx` 的 `to_bytes` 上限从 32MB 降到 10MB。
- 去掉运行路径上的 `unwrap()`（登录用户、`owner_id`、当日零点）；缓存锁全部 `unwrap_or_else(|e| e.into_inner())`，不再因锁中毒 panic。

### 16.8 验证
- `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 干净；`cargo test --locked` 36 passed。
- `tests/local/dual_run.py`（已扩充设备/联系人/日志/分组成员种子数据与 20+ 过滤分页用例，含非管理员视角）：`diffs: 0`。
- 手工验证：Content-Length 11,000,000 的 POST → 400；`/api/health` → 200；`/api/console/login` 无 CSRF → 403。

### 16.9 未做 / 已知遗留
- Python 侧 `console_api.py` 的 `user_json(with_count=True)` 仍逐用户 `count()`（N+1），与 Rust 的批量版行为一致但不做性能优化。
- `api_client.rs::apply_presets`、审计日志的逐条写入未包事务（单请求内多条审计记录，失败概率低）。

## 17. 安全审查修复（2027-01-02）

背景：安全审查覆盖 Python/Rust 两套实现、前端与部署模板，结论为高危 0、中危 0、低危 4、设计边界 1。逐项处理如下。

### 17.1 旧版登出 CSRF 校验（无需改代码）
- 疑点：`api/urls.py` 用 `csrf_exempt` 包装 `/api/user_action`，是否使 `api/views_front.py::user_logout` 的 `@csrf_protect` 失效。
- 验证：Django 默认测试客户端不校验 CSRF，会误判为 200；用 `Client(enforce_csrf_checks=True)` 实测 `POST /api/user_action?action=logout` 无 CSRF → 403，`register` 仍 200（豁免）。内层装饰器生效。
- 保留原先设计，只在 `api/tests/test_security.py` 加回归测试 `test_legacy_user_action_logout_still_requires_csrf`。

### 17.2 X-Forwarded-Proto 只采信可信代理来源（已修）
- Rust：`security::is_secure_request(behind_proxy, internal_proxy, headers, peer, trusted_cidrs)` 新增直连对端校验（`peer_is_trusted_proxy` 复用 `throttle::cidr_match` 与 `TRUSTED_PROXY_CIDRS`）；`guard` 从 `ConnectInfo<SocketAddr>` 取对端 IP；`req::Ctx::new` 用同一规则决定 `scheme`。不可信对端或拿不到对端地址时，X-Forwarded-Proto 一律忽略。
- Django：`api/throttle.py::is_trusted_proxy`；新增 `api/security_middleware.py::TrustedProxyProtoMiddleware`，`MIDDLEWARE` 首位（在 SecurityMiddleware 之前）对不可信对端 `pop HTTP_X_FORWARDED_PROTO`。
- 容器内置 nginx：`deploy/nginx.conf.template` 新增 `geo $rd_trusted_outer`（此时对端是外层反向代理）与 `map "$rd_trusted_outer:$http_x_forwarded_proto" $rd_outer_proto`（仅可信外层才透传，其他来源 `$scheme`）。`BEHIND_PROXY=1` 时 `__PROTO_DEFAULT__` 由 `$http_x_forwarded_proto` 改为 `$rd_outer_proto`（`deploy/entrypoint.sh` 与 `rust/src/standalone.rs` 同步）。
- 可信来源可配置（跨机反向代理/云 LB 场景）：`geo` 的网段不再写死，模板用占位符 `__TRUSTED_PROXY_GEO__`，由 `deploy/entrypoint.sh::trusted_proxy_geo()`（`ipaddress.ip_network(strict=False)` 校验）与 `rust/src/standalone.rs::trusted_proxy_geo()` 各自从环境变量 `TRUSTED_PROXY_CIDRS` 渲染（留空用默认 127.0.0.0/8、10.0.0.0/8、172.16.0.0/12、192.168.0.0/16、::1/128、fc00::/7；单条 IP 归一化为 /32 或 /128；`/0` 视为信任所有来源并同时展开 `0.0.0.0/0` 与 `::/0`；非法条目启动/渲染直接报错退出，避免任意文本注入配置）。应用层（Rust `security::is_secure_request`、Django `TrustedProxyProtoMiddleware`、`throttle`）读的是同一个变量，语义一致。注意：hbbs/hbbr 与 API 是否同机不受影响（`HBBS_WS`/`HBBR_WS` 只是容器 nginx 的 WebSocket 上游，受信判定只看连到 21114 的来源地址）。验证：`cargo test --locked` 37 passed（`standalone::tests::trusted_proxy_geo_follows_config`）、clippy 干净、`_dev/nginx_parity.py` 4 组用例（default/proxy/extproxy/trustany）MATCH、4 份渲染配置容器内 `nginx -t` 通过、`api.tests.test_security` 45 OK。
- 部署建议：线上 compose 的端口映射从 `21114:21114` 改为 `127.0.0.1:21114:21114`（`deploy/docker-compose.prod.yaml` 已是），确保外网只能经宝塔 nginx 进入。

### 17.3 OIDC 重定向不再把 Authorization 带给跨源目标（已修）
- Python `api/oidc.py::_SafeRedirectHandler.redirect_request`：比较 scheme/host/port（`_url_origin`），跨源时从 `headers` 与 `unredirected_hdrs` 删除 Authorization；307/308 且带请求体时拒绝跟随（返回 None）。
- Rust `api_oidc.rs::http_json_oidc`：`next.origin() != current.origin()` 时 `hdrs.retain` 去掉 authorization；307/308 且 `body.is_some()` 直接报错。

### 17.4 ID Token 校验补充 nbf 与 azp（已修）
- 两侧（`api/oidc.py::_verify_id_token` / `api_oidc.rs::verify_id_token`）：`nbf > now + leeway` 视为尚未生效、非数值拒绝；`azp` 存在时必须等于 `client_id`；`aud` 去重后多于一个且缺少 `azp` 时拒绝。

### 17.5 设计边界：成员管理权限文案对齐（仅文档）
- `ab_members` 的实际判定是有效权限 `level=3`（owner、管理员，或共享簿上被授予 permission=3 的成员），与 `docs/console_api.md` 一致。把 Python/Rust 两处 docstring 从「只有 owner / 管理员」改成与实现一致的描述。

### 17.6 验证

> 本节所列测试条数为当次运行值（36/37）；最终以 §20.4 的 40 条为准。
- `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 干净；`cargo test --locked` 36 passed（`secure_request_requires_trusted_proxy_and_https_proto` 增加公网对端 / 无对端必须拒绝的用例）。
- Django `api.tests` 全量 266 passed；新增 `OidcTokenAndRedirectHardeningTests`（nbf、azp/多受众、跨源 302 去 Authorization、跨源 307 带 body 拒绝）与 `TrustedProxyProtoMiddlewareTests`（不可信对端剥离、可信对端保留、nginx 模板 geo/map 存在）。
- `tests/local/dual_run.py`：`diffs: 0`。
- nginx 模板：release 二进制 `render-nginx` 渲染后放进容器 `nginx -t` 语法通过；`_dev/nginx_parity.py` default / proxy 两种渲染与 Rust 输出一致（脚本已同步 `__PROTO_DEFAULT__`）。

## 18. 密钥与凭据治理整改（2027-01-02）

审查结论：高 1 / 中 5 / 低 5。所有改动在 Python 与 Rust 两侧同步。

### 18.1 H-1 独立包首次生成 encryption_key 后旧密钥不落盘（已修）
- 现象：独立包无 `SECRET_ENCRYPTION_KEY` 时首次运行生成 `secrets/encryption_key`，把原 `SECRET_KEY` 仅塞进当前进程的 `SECRET_ENCRYPTION_OLD_KEYS`；下次重启该文件已存在不再补旧密钥，v2 密文报 `encryption key id is not configured`。涉及 `api_oauthprovider.client_secret`、`api_systemsetting.oidc_client_secret`、`api_oidclogin.access_token`、`api_addressbookpeer.password`。
- 修法：`rust/src/standalone.rs` 新增 `read_old_keys` / `append_old_key`（O_APPEND、0600、去重），`deploy/standalone.py` 新增 `_read_old_keys` / `_append_old_key`。新生成 encryption_key 时把上一把 `SECRET_KEY` 追加进 `secrets/encryption_old_keys`；每次启动把该文件与 env `SECRET_ENCRYPTION_OLD_KEYS` 合并（去掉等于当前密钥的项）再使用。

### 18.2 M-1 缺少轮换命令、文案不实（已修）
- Rust 新增 `rustdesk-api rotate-secrets [--dry-run]`（`rust/src/rotate.rs`，子命令挂在 `standalone::cli_dispatch`）：按 Python `api/management/commands/rotate_secrets.py` 的表清单扫描 `api_addressbookpeer.password`、`api_oauthprovider.client_secret`、`api_oidclogin.access_token`、`api_systemsetting.value`（`key = '\''oidc_client_secret'\''`）；`needs_rotation` 为真才 `SecretStore::rotate`（先解密成功再加密）；全部在事务内，任何解密失败回滚并输出 `敏感字段轮换失败（未写入任何改动）：…`；改写 systemsetting 后删除缓存键 `syssetting:<key>`。输出与 Python 一致：`已轮换的字段数：N` / `需要轮换的字段数：N（dry-run，未写入）`。
- `SecretStore::rotate` 新增（`rust/src/crypto.rs`）；`.env.example` 第 13 行改为说明需要执行 `rotate_secrets` / `rotate-secrets`，不再声称「自动升级」；新增 `TOKEN_ABSOLUTE_TTL_SECONDS` 说明。

### 18.3 M-2 数据与密钥文件权限（已修）
- Rust：`db.rs` 连接初始化后（unix）把 db 文件与 `-wal`/`-shm` chmod 0600；独立包 `bootstrap` 把 `data`、`data/{db,records,logs}` chmod 0700。
- Python：`api/db_pragmas.py::_restrict_permissions` 在连接创建时 chmod 0600；`deploy/standalone.py::_prepare_environment` 开头 `os.umask(0o077)` 并 chmod 0700 各级目录。

### 18.4 M-3 令牌续期缺少绝对上限（已修）
- 新配置 `TOKEN_ABSOLUTE_TTL_SECONDS`（默认 90 天；0 = 不限制）：`rust/src/config.rs`、`rustdesk_server_api/settings.py`、`.env.example`、`docs/deployment.md`。
- Rust `auth::renewal_expiry(now, created, ttl, absolute_ttl)`：超前则返回 `now + ttl`，逼近上限时钳到 `created + absolute_ttl`，已到上限返回 `None`（不续期）；Bearer 路径（`authenticate_client`）与心跳路径（`api_client.rs` heartbeat 先查 `create_time, expires_at` 再条件更新）都改用该函数。
- Python `client_auth.renewal_expires_at(now, create_time)` 与之对应：`authenticate_client` 续期与 `api/views_api.py` 心跳续期都用它，且不再在续期后越过上限。
- 签发时重置锚点：Rust `issue_token` 的 `ON CONFLICT … DO UPDATE` 增加 `create_time = excluded.create_time`；Python `issue_token` 的 defaults 增加 `create_time: now`（重新登录=新令牌，重新起算绝对有效期）。令牌值本身仍不轮换（客户端只保存旧值，轮换会踢掉在线设备）。
- 单测：`auth::tests::renewal_expiry_respects_absolute_ttl`。

### 18.5 M-4 加密失败静默降级（已修）
- `rust/src/api_ab.rs`：新增 `apply_peer_fields(...) -> Result<(), String>`，peer 新增/更新的加密失败一律冒泡并由调用方返回 500；`peer_json` 解密失败写日志并空串；legacy 路径同样处理。
- `rust/src/api_client.rs`：`apply_presets(...) -> Result<(), String>`，预设地址簿口令加密失败返回 500（`sysinfo` 不再回 `SYSINFO_UPDATED`）；其余早退改为 `Ok(())`。

### 18.6 M-5 依赖漏洞（已修）
- `rust/Cargo.toml`：`rusqlite 0.37 → 0.44`、`r2d2_sqlite 0.31 → 0.39`，`libsqlite3-sys 0.35.0 → 0.41.0`（存在 RUSTSEC-2026-0459 / CVE-2026-119375 的版本已移除），`Cargo.lock` 已更新。`cargo audit` 当时只剩 `chrono 0.4.46` 的 unmaintained 提示（RUSTSEC-2026-0543）；后于 §20.2 迁移到 `time`，现已 0 warnings。

### 18.7 L-1 初始化密钥外泄（已修）
- Rust `standalone::on_ready` 不再打印 `WEB_SETUP_TOKEN`，只打印密钥文件路径；Django `deploy/standalone.py` 同。
- 初始化成功后删除 `<DATA_DIR>/setup_token` 并移除进程环境变量（Rust `console_api::setup_sync` 提交后、Python `api/console_api.py` 事务成功后）。

### 18.8 L-2 Debug 明文（已修）
- `rust/src/config.rs::Config` 与 `rust/src/auth.rs::{ClientToken, Session}` 改为手写 `fmt::Debug`：`secret_key`、`secret_encryption_key`、`web_setup_token`、`oidc_client_secret`、`health_token`、令牌明文、`session.key`、`csrf_token`、`auth_hash` 输出 `<redacted>`。

### 18.9 L-3 上游 OIDC 错误回显（已修）
- Rust `api_oidc.rs`：上游 HTTP 错误只回 `OIDC 请求失败：HTTP <code>`（详情写 stderr）；回调 `error_description` 只记日志，浏览器只看到 `error` 参数。
- Python `api/oidc.py::_http_json` 与 `api/views_pro.py::oidc_callback` 同步（logger.warning 记详情）。

### 18.10 L-4 CI 硬编码测试密钥（已修）
- `.github/workflows/ci.yml` 删除固定 `SECRET_KEY`，改为 step 内 `secrets.token_urlsafe(50)` 写入 `$GITHUB_ENV`；`docker.yml`、`docker-rust.yml` 的 `RUSTDESK_KEY` 改为运行时 `secrets.token_hex(16)`。

### 18.11 L-5 密文识别过宽（已修）
- 两侧只把「结构完全合法」的 `enc:v1:<token>` / `enc:v2:<16位hex kid>:<token>` 当密文（token 仅 base64url 字符）；其余 `enc:v…` 开头文本按明文处理（加密时跳过判断不再误伤）。Rust `crypto::is_ciphertext_shape`、Python `api/secret_store.py::is_encrypted` / `_ciphertext_body`；`needs_rotation` 相应简化；`api/tests/test_security.py` 原用例改为 `test_unknown_cipher_version_is_treated_as_plaintext`。

### 18.12 验证
- Rust：`cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 干净；`cargo test --locked` 38 passed（新增 `renewal_expiry_respects_absolute_ttl`）；`cargo audit` 当时仅剩 chrono unmaintained 警告（后见 §20.2）。
- Python：`ruff check .` 通过；`python manage.py test api.tests` 274 passed。
- 双跑对比：`tests/local/dual_run.py` → `diffs: 0`。
- `rotate-secrets` 手测（`_dev/test_rotate.py`，临时副本库）：当前密钥下 dry-run 输出 `需要轮换的字段数：0`；换新密钥 + 旧密钥后 `已轮换的字段数：2`（oauth provider secret 与 systemsetting）；再次执行 `已轮换的字段数：0`；库中密文前缀由 `enc:v2:<旧kid>:` 变为 `enc:v2:<新kid>:`。

## 19. 发布准备（v2.0.0）

按发布标准补齐代码、工作流与文档：

### 19.1 版本号
- `version.py` 与 `rust/src/config.rs::APP_VERSION` 同步改为 `v2.0.0`（两处不一致会导致 `/api/health` 双跑差异）；`rust/Cargo.toml`、`Cargo.lock` 均为 `2.0.0`。
- `deploy/docker-compose.quickstart.yml` 镜像标签改为 `ghcr.io/yunxilyf/rustdesk-api:2.0.0`；`docs/deployment.md` 的 health 示例版本同步为 `v2.0.0`。

### 19.2 工作流
- `.github/workflows/ci.yml` 新增 `rust` job：`cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings`、`cargo test --locked`。
- `.github/workflows/docker-rust.yml` 在原有「构建 + 运行时冒烟」后新增 GHCR 推送（`docker/login-action` + `docker/metadata-action` + `docker/build-push-action`）：标签带 `-rust` 后缀（`latest-rust`、`2.0.0-rust`、`2.0-rust`、分支名-rust），与 Python 镜像的 `latest`/`2.0.0` 互不覆盖；仅 `linux/amd64`；不推 Docker Hub。
- `.github/workflows/standalone-rust.yml` 保持 tag `v*` 时构建 linux-x86_64 与 windows-x64 独立包并附到 Release（文件名 `rustdesk-api-server-<版本>-<平台>-rust.zip|tar.gz`）。
- `docker.yml` 的冒烟 `RUSTDESK_KEY` 改为运行时随机生成（L-4 整改）。

### 19.3 文档同步
- 修正过时描述：`.env.example` 末尾「仅支持进程内缓存 / CACHE_BACKEND 不生效」改为「SQLite + `CACHE_BACKEND=db|locmem`，`CACHE_URL` 启动报错」；`docs/deployment.md` 差异表去掉「`CACHE_URL` 不生效」并补充「Rust 预构建镜像仅 amd64」；`docs/rust_rewrite_plan.md` §11.3 标注为历史记录。
- 补充 `SESSION_COOKIE_AGE`（两侧都读、此前任何文档未写）到 `.env.example` 与 `docs/deployment.md` 变量表。
- README / README_EN 的镜像与差异描述与上述一致。

### 19.4 本地验证（2027-01-02）
- Rust：`cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 干净；`cargo test --locked` 38 passed。
- Python：`ruff check .`、`ruff format --check .` 通过；`manage.py test api.tests` 274 passed。
- 双跑：`tests/local/dual_run.py` → `diffs: 0`。
- 独立包：`python rust/deploy/package.py` 产出 `rustdesk-api-server-2.0.0-windows-x64-rust.zip`（21,209,920 字节，SHA-256 `7b318c89eb46657a67c9aeb888c7cd97862b3b6c3b9011c894b586c4b7242e24`；**旧构建**，chrono→time 迁移后已重新打包，现行包与 SHA-256 见 §20.4），`tests/local/standalone_rust.py` 以该发行目录跑 29 项全 PASS（含「横幅只显示初始化密钥文件路径、不打印明文」的新断言）。
- 容器镜像：`docker build -f rust/Dockerfile -t rustdesk-api:2.0.0-check .` 成功；运行时冒烟 `/api/health` → `version: v2.0.0`、`/console/` 200、`/web/` 匿名 302、`/web/rd-config.js` 401、`/api/webclient/auth` 401、`/ws/id` 无 Origin 403 / 同源 Origin 401 / 跨源 Origin 403、webroot 无 world-writable 文件。
- 修复 Linux-only 编译错误：`rust/src/db.rs` 的 `#[cfg(unix)]` 权限块原本在 `with_init` 闭包里借用 `db_path`（`'static` 不满足，E0521），Windows 本机构建不编译该块所以一直没发现；改为闭包 move 持有 `db_file`（`#[cfg(unix)]` 绑定，避免非 Unix 的 unused 警告）。Linux 编译由上述 Docker 构建覆盖；在 `rust:1-bookworm` 容器内挂载仓库运行 `cargo test --locked` 也通过 38 项（注意容器需可写挂载：`migrate.rs` / `standalone.rs` / `web.rs` 的测试把临时目录建在 crate 的 `target/` 下）；同一容器内 `rustup component add clippy && cargo clippy --all-targets --locked -- -D warnings` 也通过（EXIT=0），与 CI `rust` job 的步骤一致。

### 19.5 发布步骤
1. 提交 `feat/rust-rewrite-2.0` 并合并到 `main`。
2. 在 `main` 上打 tag `v2.0.0` 并推送：触发 `ci`、`docker`（Python 镜像 2.0.0/latest）、`docker-rust`（GHCR `2.0.0-rust`/`latest-rust`）、`standalone` 与 `standalone-rust`（Release 附件）。
3. 检查 Release 页面 8 个附件（Python：linux-x86_64.tar.gz / windows-x64.zip 各带 .sha256；Rust：linux-x86_64.tar.gz / windows-x64.zip 各带 .sha256，文件名带 `-rust`），以及 GHCR 的 `2.0.0`/`latest` 与 `2.0.0-rust`/`latest-rust` 标签。

## 20. 上线标准收尾（2027-01-02 晚）

### 20.1 移除死代码与 `#![allow(dead_code)]`
- `rust/src/main.rs` 顶部的 `#![allow(dead_code)]` 已删除，编译警告不再被全局屏蔽；随之删除 25 处无用项：`api_client` 的 `PooledConn`/`ok_empty`/旧 `webclient_login`、`console_api` 的 `LikePat`/`like_pat`/旧 OAuth 选项辅助/`Group.updated_at`/旧 `console_index`、`crypto::b64_std_decode`、`db::now_text`、`models::device_by_rid_uuid*` 与 `User.oidc_subject`/`Device.create_time` 等未用字段、`req::Ctx.state`、`util::now_ms`/`fmt_db_seconds`。
- 原 `like_pat_follows_sqlite_like_semantics` 单测改写为 `like_sql_escapes_and_matches_sqlite_like_semantics`（直接对内存 SQLite 验证 `LIKE ? ESCAPE '\'` 的 ASCII 大小写与 NUL 截断行为）；`util` 单测改为断言 `parse_dt`/`fmt_dt` 的输出。

### 20.2 时间库 `chrono` → `time`
- 背景：`cargo audit` 报告 `chrono 0.4.46` unmaintained（RUSTSEC-2026-0543，无漏洞、上游无修复版本，建议改用 `time`/`jiff`）。
- `rust/Cargo.toml` 改为 `time = { version = "0.3", features = ["macros", "parsing", "formatting"] }`（锁文件 0.3.55）；`Cargo.lock` 中不再有 `chrono`。
- 时间逻辑集中在 `rust/src/util.rs`：`LocalDateTime = time::PrimitiveDateTime`，`now()` = UTC 转 `+08:00` 的朴素本地时间；`fmt_dt`/`fmt_dt_seconds`/`fmt_dt_iso` 保持 Django 的文本形态（微秒为 0 省略小数，否则 6 位）；`parse_dt` 接受 `YYYY-MM-DD[ T]HH:MM:SS[.f]` 与 RFC 3339 偏移时间（转 +08:00 本地时间）。其余文件的 `Duration::seconds/hours/days`、`whole_seconds()`、`unix_timestamp()` 逐点替换，无行为变化。
- 新增单测：`parses_fraction_digits_and_offsets_like_chrono`（1–9 位小数、`+08:00`/`-08:00` 跨日换算、非法日期/缺秒拒绝）、`iso_formatter_keeps_seconds_and_micros`。已知差异：`time` 的解析对超过 9 位的小数秒更宽松（截断到纳秒，不再拒绝），不影响库内数据。

### 20.3 客户端契约基线更新
- `docs/client_api_contract.md` 标题与基线由 1.5.3（`91de8e8e…`）更新为 1.5.5（`c8fcee54fa301850cbe22190e0c2dc38ba4f67bf`，Flutter 1.5.5+73）；对照 1.5.3→1.5.5 客户端源码确认 `/api/*` 的路径、方法、请求体与成功判据均未变化，仅心跳空闲间隔改为客户端选项控制、心跳不再携带 `preset-address-book-password`，已在文档中注明。

### 20.4 验证（2027-01-02 晚）
- `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 干净；`cargo test --locked` 40 passed；`tests/local/dual_run.py` → `diffs: 0`。
- `cargo audit`：0 vulnerabilities、0 warnings（`chrono` 已移除）。
- Linux：`rust:1-bookworm` 容器内挂载仓库 `cargo test --locked` → 40 passed（EXIT=0）。
- 独立包：`python rust/deploy/package.py` 重新产出 `rustdesk-api-server-2.0.0-windows-x64-rust.zip`（21,221,038 字节，SHA-256 `4a5c58cf5360f638611913bb7aeded353b8ed419469aad63759126fed89cdfc8`）；`tests/local/standalone_rust.py` 29 项全部通过。
- 该批改动仅涉及 Rust 源码、`rust/Cargo.toml`、`rust/Cargo.lock` 与两份文档。

