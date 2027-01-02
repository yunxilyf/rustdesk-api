# 独立运行版（Linux / Windows）

这是打包好的免安装服务端，不需要安装 Python、Docker 或数据库。

## 运行

**Linux**

```bash
tar -xzf rustdesk-api-server-linux-x86_64.tar.gz
cd rustdesk-api-server
chmod +x rustdesk-api-server
./rustdesk-api-server
```

**Windows**

解压 zip，进入 `rustdesk-api-server` 目录，双击 `rustdesk-api-server.exe`，或在命令行运行：

```bat
cd rustdesk-api-server
rustdesk-api-server.exe
```

启动后终端会打印访问地址，例如：

```
================================================================
  RustDesk API Server 已启动
  控制台（本机）：  http://127.0.0.1:21114/console/
  控制台（局域网）：http://192.168.1.20:21114/console/
  网页远控：        http://127.0.0.1:21114/web/（需先登录控制台）
  健康检查：        http://127.0.0.1:21114/api/health
  数据目录：        /path/to/rustdesk-api-server/data
  按 Ctrl+C 停止服务
================================================================
```

- 用浏览器打开上面的控制台地址（服务器无桌面环境时不会自动拉起浏览器，复制地址即可）。
- 免安装包已内置网页远控：首次启动会把内置的 Web 客户端解压到 `data/webroot/web`。登录控制台后点侧栏「网页远控」，或直接打开 `http://<IP>:21114/web/`（未登录时会提示先登录，登录后自动进入并复用控制台登录态，无需二次登录）。
- 免安装版没有 nginx 代理 WebSocket，网页远控需要直连 hbbs/hbbr 的 WebSocket 端口（`21118`/`21119`）。在 `.env` 里填好 hbbs 公钥，并按需配置服务器地址：

  ```ini
  # 仅填服务器 IP 或基础端口（21116/21117）：Web 核心对 IP 会自动 +2 连接 21118/21119
  # 如果 hbbs/hbbr 与本程序在同一台机器且使用默认端口，ID_SERVER/RELAY_SERVER 可留空
  ID_SERVER=192.168.1.20
  RELAY_SERVER=192.168.1.20
  RUSTDESK_KEY=<hbbs 的 id_ed25519.pub 内容>
  ```

  - 如果 hbbs/hbbr 就在本机，写本机局域网 IP（不要写 `127.0.0.1`，否则其他电脑的浏览器连不到）；**不要**把 `ID_SERVER` 写成 `IP:21118`（会被自动 `+2` 拼成 `21120`），若使用非标准 WS 端口请写显式地址，例如 `ws://192.168.1.20:21118/ws/id`。
- 客户端里把「API 服务器」填成 `http://<这台机器的IP>:21114`
- 首次启动会自动创建 `data/` 目录（数据库、录像、日志）与 `secrets/` 目录（密钥），并生成 `secrets/secret_key`、`secrets/encryption_key`，无需任何配置。

## 可选配置

在可执行文件旁新建 `.env`（参考包内的 `.env.example`），常用项：

| 变量 | 说明 | 默认 |
| --- | --- | --- |
| `PORT` | 监听端口 | `21114` |
| `DATA_DIR` | 数据目录 | 可执行文件旁的 `data/` |
| `ALLOWED_HOSTS` | 允许的域名/IP，逗号分隔 | 自动使用本机、探测到的局域网 IP 和主机名（不含 `*`） |
| `SECRET_KEY` | Django 主密钥，不填则自动生成并保存到 `secrets/secret_key` | 自动生成 |
| `SECRETS_DIR` | 保存 `secret_key`、`encryption_key` 的目录；放在 `DATA_DIR` 之外 | 程序目录旁的 `secrets/` |
| `ALLOW_REGISTRATION` | 是否允许自助注册 | `0` |
| `TOKEN_TTL_SECONDS` | 客户端令牌有效期（滑动） | 30 天 |
| `HTTPS` / `BEHIND_PROXY` | 放在 HTTPS 反向代理后时设为 `1` | `0` |
| `TRUSTED_PROXY_COUNT` | 多层代理（如 CDN + nginx）时的可信代理跳数 | 自动推导 |
| `TRUSTED_PROXY_CIDRS` | 可信代理网段，逗号分隔；仅这些来源的 `X-Forwarded-For` 会被采用 | 仅回环与私网 |
| `SECRET_ENCRYPTION_KEY` | 数据库敏感字段的加密主密钥；不填则由 `SECRET_KEY` 派生（独立包会自动生成并保存到 `secrets/encryption_key`） | 自动生成 |
| `SECRET_ENCRYPTION_OLD_KEYS` | 轮换期间临时保留的旧加密主密钥，逗号分隔；迁移完成后移除 | 留空 |
| `OIDC_CLIENT_FLOW` | 设为 `1` 才启用客户端轮询式第三方登录（发起、回调和轮询须同来源 IP）；控制台网页登录不受此开关影响 | `0` |
| `AUTO_BIND_ON_LOGIN` | 登录时自动绑定未归属设备；默认关闭，建议管理员在控制台分配 | `0` |
| `SYSINFO_ALLOW_PRESETS` | 是否处理匿名 sysinfo 的 `preset-*` 字段；开启时还要求设备已归属并匹配 UUID | `0` |
| `SYSTEMINFO_RATE_LIMIT` / `HEARTBEAT_RATE_LIMIT` / `AUDIT_RATE_LIMIT` | 匿名接口每 IP 每分钟上限，`0` 关闭 | `300` / `600` / `300` |
| `ID_SERVER` | 网页远控信令服务器（IP 填裸 IP 或 `:21116`，不要填 `:21118`；或填显式 `ws(s)://...`） | 当前访问 IP/域名 |
| `RELAY_SERVER` | 网页远控中继服务器（同机同域一般留空；IP 填裸 IP 或 `:21117`） | 留空 |
| `API_SERVER` | 网页远控调用的 API 地址 | 当前请求地址 |
| `RUSTDESK_KEY` | hbbs 公钥（`id_ed25519.pub` 内容，网页远控连接必填） | 留空 |
| `WEBCLIENT_ROOT` | 网页远控静态目录，一般不用改 | `data/webroot/web` |

如需关闭自动打开浏览器，设置 `OPEN_BROWSER=0`。修改端口示例：

```bash
PORT=8080 ./rustdesk-api-server
```

## 安全提示

- 首次初始化控制台需要「初始化密钥」：首次启动时保存在 `data/setup_token`（权限 0600），终端只显示该文件路径、不打印明文；初始化完成后程序会自动删除该文件。
- 程序默认监听 `0.0.0.0` 以便局域网客户端连接；如果要暴露到公网，请放在 HTTPS 反向代理之后，并设置 `HTTPS=1`、`BEHIND_PROXY=1`，把 `ALLOWED_HOSTS` 限制为实际域名。
- `data/` 目录包含数据库与日志；`secrets/` 目录包含 `secret_key` 与 `encryption_key`，请分别限制目录权限。不要将两个目录打包到同一份可下载备份中。
- 默认使用 SQLite，适合单机 / 小团队；多实例部署请改用 PostgreSQL（见 `docs/deployment.md`；仅 Python 版支持 PostgreSQL，Rust 版只有 SQLite）。

## 备份与升级

- 备份：停止程序后复制整个 `data/` 目录；另外将 `secrets/`（或 `SECRET_KEY`、`SECRET_ENCRYPTION_KEY` 环境变量）单独加密备份。只用 `data/` 恢复时仍可启动，但 OAuth/OIDC 已保存密钥与 OIDC 令牌需要重新录入/登录。
- 升级：下载新版本可执行文件覆盖旧的，保留 `data/` 与 `secrets/`；Python 版启动时自动执行数据库迁移，Rust 版只在空库时建表、并自动补建索引与会话表（结构升级见 `docs/rust_rewrite_plan.md`）。

## 说明

- 打包版使用 SQLite，适合单机 / 小团队；设备规模较大时建议改用 Docker + PostgreSQL（见仓库 `docs/deployment.md`；仅 Python 版，Rust 版只有 SQLite）。
- 如果需要开机自启，Linux 可用 systemd，Windows 可用「任务计划程序」触发这个可执行文件。
