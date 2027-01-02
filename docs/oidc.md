# 第三方登录（OIDC / Google / GitHub）

> Python 与 Rust 两种后端实现的行为一致（同样的端点、Provider 配置与安全校验），见 `docs/rust_rewrite_plan.md`。

服务端支持**多种第三方登录方式并存**：可以是任意标准 OIDC 提供方（Keycloak、Authentik、
Microsoft Entra ID、Okta、Auth0 等），也可以直接接 Google 或 GitHub。控制台登录页会列出所有启用且配置完整的提供方；客户端登录页只有在 `OIDC_CLIENT_FLOW=1`（默认 0）时才
把所有启用的方式渲染成并列按钮（默认 `/api/login-options` 返回 `[]`）；点击后浏览器打开提供方的登录页，认证完成后自动回到客户端。

| 类型 | 协议 | 需要 Issuer | 说明 |
|---|---|---|---|
| `oidc` | OIDC 授权码 + PKCE | 是 | 任意兼容 OIDC 的 IdP，走 discovery |
| `google` | OIDC 授权码 + PKCE | 是（保存时必填；代码内默认值 `https://accounts.google.com`） | Google Workspace / 个人 Google 账号 |
| `github` | OAuth2 授权码 | 否 | GitHub 不是标准 OIDC，服务端直接调 GitHub API 取用户信息 |

## 1. 在提供方创建客户端

所有类型都使用同一个回调地址（Redirect URI / Authorization callback URL）：

```text
https://<你的 API 域名>/api/oidc/callback
```

本地调试可以是 `http://127.0.0.1:21114/api/oidc/callback`。

各类型需要的 scope（留空即用默认值）：

| 类型 | 默认 scope |
|---|---|
| `oidc` | `openid profile email` |
| `google` | `openid profile email` |
| `github` | `read:user user:email` |

> 对 `oidc`，Issuer 是 discovery 文档的根地址，例如 Keycloak 的
> `https://id.example.com/realms/main`，服务端会请求
> `<issuer>/.well-known/openid-configuration`。

## 2. 在控制台配置

仅**管理员**可见、可修改（普通用户读取 `/api/console/settings` 不会返回任何登录方式配置，写入返回 403）。

以管理员登录 `/console/` → 「个人设置」→「第三方登录」，点「添加登录方式」，每个方式包含：

| 字段 | 说明 |
|---|---|
| 类型 | 通用 OIDC / Google / GitHub |
| 标识（op） | 服务端内部标识，1–32 字符（字母、数字、下划线、短横线），不可重复；保存后不可修改（它参与账号绑定，改标识等于换一个登录方式） |
| 按钮名称 | 客户端登录页显示的按钮文字，默认为标识 |
| 排序 | 数字，小的排前面 |
| Issuer | 仅 `oidc`（及 `google`）必填，必须是 HTTPS URL，末尾不带 `/`；仅 `DEBUG=1` 时允许本机 `http://localhost/127.0.0.1/[::1]` 调试 |
| Client ID | 提供方分配的客户端 ID |
| Client Secret | 提供方分配的密钥；已保存时留空表示不修改 |
| Scopes | 可选，留空用默认值 |
| 自动注册 / PKCE | 默认开启；GitHub 无 PKCE，可忽略 |

保存是**整表同步**：提交列表里没有的登录方式会被删除；每张卡片右上角的开关控制该方式是否启用。

保存后立即生效。需 `OIDC_CLIENT_FLOW=1`（默认 0 时返回 `[]`，客户端登录页不显示按钮）；开启后客户端重新打开登录框时 `GET /api/login-options` 返回：

```json
["common-oidc/[{\"name\":\"公司 SSO\"},{\"name\":\"GitHub\"}]", "oidc/company", "oidc/github"]
```

- 第一项是完整按钮列表，新客户端（RustDesk 1.5.x）据此一次性渲染全部按钮，并把这些
  `name` 原样作为 `op` 回传给 `/api/oidc/auth`；
- 其后的 `oidc/<op>` 只用于兼容只认单元素的旧客户端。

> 服务端解析 `op` 时先按标识精确匹配，再按**按钮名称**唯一匹配，所以按钮名称可以起中文名。

回调地址优先读 `OIDC_REDIRECT_URI`；未设置时按当前请求的协议与 Host（或反向代理传入的 Host）拼接（不接受客户端上报的域名）；控制台展示的回调地址另按 `HTTPS`/`BEHIND_PROXY` 或请求 Host 推断。生产环境建议显式设置，
避免反向代理改写 Host 导致控制台提示与实际回调不一致。

### 用环境变量配置单一 IdP（兼容旧部署）

数据库里没有任何登录方式时，服务端会回退到下面这组环境变量（控制台配置优先）：

```dotenv
OIDC_ISSUER=https://id.example.com/realms/main
OIDC_CLIENT_ID=rustdesk-api
OIDC_CLIENT_SECRET=your-client-secret
OIDC_BUTTON_LABEL=公司 SSO
OIDC_SCOPES=openid profile email
# 固定回调地址（不填则按当前请求的协议与 Host 拼接）
# OIDC_REDIRECT_URI=https://rustdeskapi.example.com/api/oidc/callback
# 是否自动创建本地账号（默认 true）
# OIDC_AUTO_CREATE=1
```

## 3. 账号映射

- 每个第三方身份记录在 `UserOauth`（`op` + `oauth_type` + `issuer` + `openid` 唯一），一个本地账号可绑定多个提供方；
- `openid` 取提供方的稳定主体标识：OIDC/Google 是 `sub`，GitHub 是用户数字 `id`；
- 用户名依次取 `OIDC_USERNAME_CLAIM`（默认 `preferred_username`）、`email`、`name`、`sub`，
  去掉邮箱域名并过滤非法字符；重复时自动加 `-1`、`-2` 后缀；
- 首次登录默认创建普通账号（自动注册开启时）；管理员可在「用户」页调整角色；
  自动建号需要同时满足两个条件：该登录方式开了 `auto_register`，且控制台「允许注册」开关为开；
  管理员关闭注册后，任何第三方授权都只能登录已绑定/已存在的账号；
- 本地账号没有可验证的邮箱状态，因此**不会**按同邮箱自动关联已有本地账号；未绑定主体时只能自动创建新账号，或由管理员先完成绑定；
- 邮箱**未**通过验证时不会把该邮箱写进账号资料；
- 历史单 IdP 部署里写在 `UserProfile.oidc_subject` 的主体仍可命中并自动补一条绑定记录。

### 控制台登录

配置好登录方式后，控制台登录页会自动出现「或使用第三方账号」按钮（数据来自
`GET /api/console/login-options`），点击后跳 `GET /api/oidc/console/auth?op=<op>`：

1. 服务端生成 state（+PKCE），把这次握手记成 `OidcLogin(flow=console)`，同时给浏览器种一个
   HttpOnly 的短效 `oidc_console_state` cookie，然后 302 到提供方；
2. 提供方回调 `/api/oidc/callback`，服务端先核对 state 与 cookie 是否同源同浏览器，
   再换 token、解析账号（不一致直接 400，避免有人把自己的登录链接发给别人）；
3. 成功后**建立控制台 Session** 并 302 回 `/console/`（当入口带白名单参数 `next=/web/` 时直接 302 回 `/web/`），删掉这条 `OidcLogin` 并清除 cookie；
   失败则显示具体原因（如账号被禁用、未注册、已关闭自助注册等）；未验证邮箱不会失败，只是不写入账号邮箱。

与客户端流程共用同一份登录方式配置；控制台流程不签发 RustDesk 客户端令牌，
也不会把 token 回传给浏览器。

## 4. 安全说明

- 登录方式配置仅管理员可读写；`client_secret` 与 OIDC 令牌在数据库以 Fernet 密文保存，管理后台不回显密钥，
  主密钥由 `SECRET_ENCRYPTION_KEY`（未设置时由 `SECRET_KEY` 派生）提供；更换任一密钥后需重新录入第三方登录密钥；
- 服务端发现文档、令牌端点和 JWKS 只允许 HTTPS，并校验解析后的目标为公网地址、重定向逐跳检查，避免 SSRF；
  OIDC `id_token` 使用提供方 JWKS 校验 RS256/384/512 签名以及 `iss`、`aud`、`exp`、`iat`、`nonce`、`sub`，
  userinfo 返回的 `sub` 必须与 `id_token` 一致；
- `POST /api/oidc/auth` 有按 IP 的每小时限流（`OIDC_MAX_PER_HOUR`，默认 60）；登录 state 5 分钟过期且一次性使用；
- **客户端轮询式第三方登录默认关闭**（`OIDC_CLIENT_FLOW=0`）：官方客户端拿到的 `state` 同时就是轮询凭据，
  服务端无法证明轮询方就是完成登录的浏览器；若登录链接被转发，发起人可能在他人完成登录后取走令牌。
  控制台网页登录使用 HttpOnly 绑定 cookie 的流程，不受此开关影响。只有评估并接受该风险后才设置
`OIDC_CLIENT_FLOW=1`；开启后发起、回调和轮询必须来自同一来源 IP（跨 IP 转发的登录链接会被拒绝），并应使用 HTTPS、监控登录异常。
- 使用 PKCE（S256）+ state（GitHub 分支只用 state，GitHub 不支持 PKCE）；
- 生产必须使用 HTTPS；回调地址必须与提供方登记值完全一致；
- 无论邮箱是否经过提供方验证，都不会按邮箱关联已有本地账号；已停用账号无法通过第三方登录；
- 登录成功后签发与密码登录相同的 30 天滑动 token，改密/禁用账号会删除其 token；
- 控制台登录用 IDP 回调建立 Django Session（`auth_login`），会话 cookie 与其他登录方式一致；
  state 还额外绑定一个 HttpOnly cookie，回调时校验，防止登录 CSRF（把攻击者的账号登进受害者浏览器）；
  关闭「允许注册」后第三方授权无法新建账号，只能登录已存在的账号；
- 登录方式全部停用后，服务端不会回退到 `OIDC_*` 环境变量（只有数据库里一条配置都没有时才回退），
  避免管理员停用后按钮又「复活」。

## 5. 排查

| 现象 | 原因 |
|---|---|
| 客户端没有第三方按钮 | `OIDC_CLIENT_FLOW=0`（默认）时 `login-options` 返回 `[]`；或没有任何启用的登录方式。客户端列表不过滤配置完整性，缺字段会在点击后报错 |
| 控制台登录页没有第三方按钮 | 没有启用且配置完整的提供方（缺 issuer / client_id / client_secret 会被过滤）；另外确认浏览器能访问 `/api/console/login-options`（它匿名可读，401/403 说明被反向代理拦了） |
| 提示「登录方式不存在或已停用」 | 客户端回传的 `op` 与标识、按钮名称都不匹配，或该方式被停用/删除 |
| 浏览器报 `redirect_uri_mismatch` | 提供方登记的回调地址与 `/api/oidc/callback` 不一致（协议/域名/端口都要一致） |
| 客户端一直等待 | 浏览器没有完成回调，或 `/api/oidc/callback` 无法从公网访问 |
| 回调页提示「无法完成登录」 | 非预期服务端异常（业务失败如 token 交换失败、userinfo 缺 `sub`、关闭自动注册等会直接显示具体原因），查看服务端日志 |
| 提示「管理员已关闭自助注册」 | 该第三方身份还没有本地账号，需管理员在「用户」页建号并绑定，或临时打开「允许注册」 |
| 提示「登录请求与当前浏览器不匹配」 | 回调不是在发起登录的那个浏览器里打开的（或 cookie 被清掉），回控制台登录页重新点一次 |
| 登录后没有账号 | 自动注册关闭，且该第三方身份未绑定任何本地账号 |

服务端日志会记录 `OIDC auth start failed` / `OIDC callback rejected` / `OIDC callback failed`
及具体原因（不含 secret）。
