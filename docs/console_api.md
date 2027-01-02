# 控制台 API 契约（/api/console）

本契约同时约束仓库中的两份后端实现：Django 版（`api/console_api.py`）与 Rust 版（`rust/src/console_api.rs`），两者响应形态一致；实现差异见 `docs/rust_rewrite_plan.md` §13。

前端：Vue 3 + Vite + TDesign Vue Next，产物部署在 `/console/`。
认证：Django Session Cookie（`sessionid`），所有请求 `credentials: 'include'`，JSON body。
CSRF：所有非 GET/HEAD/OPTIONS/TRACE 请求必须带 `X-CSRFToken` 头，值取自 `csrftoken` Cookie（前端 `frontend/src/api.js` 自动附加）；有会话时还要等于 `session.csrf_token`。缺失或不匹配返回 403——Python 版是 Django 默认的 403 HTML 页，Rust 版是 JSON `{"ok":false,"msg":"CSRF 校验失败"}`。
未登录返回 **401** `{"ok": false, "msg": "未登录"}`；已登录但账号被禁用返回 **403** `{"ok": false, "msg": "账号已禁用"}`。
权限：`is_admin=true` 为管理员；普通用户只能看自己的数据：设备、连接日志按 `RustDeskPeer.uid` 归属（`_my_rids`）过滤，地址簿另按 `visible_abs` 规则（自己拥有的 + 被显式授权成员的共享簿）过滤；访问管理接口返回 **403** `{"ok": false, "msg": "无权限"}`（设置接口例外，非管理员是 `需要管理员权限`）。

通用列表响应：`{"total": <int>, "list": [ ... ]}`；分页参数 `current`（从 1 开始）、`pageSize`（默认 20，上限 200，越界自动夹取）。例外：`GET /api/console/addressbooks/<guid>/members` 返回 `{members, users}`（见地址簿一节）。
时间格式：`YYYY-MM-DD HH:MM:SS`；布尔字段用 true/false。

## 认证

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| PATCH | `/api/console/me` | 本人修改 `display_name` / `email`（邮箱仅备注）；也接受 PUT/POST。成功 `{ok:true, user:User}`；校验失败 400 `显示名最多 64 个字符` / `邮箱格式不正确` / `没有需要更新的字段` |
| POST | `/api/console/login` | `{username, password}` | `{ok:true, user:User}`；失败 400 `{ok:false,msg}` |
| POST | `/api/console/logout` | — | `{ok:true}`；同时撤销当前会话对应的 Web 端令牌并通过跨标签页通知断开正在进行的网页远控 |
| GET | `/api/console/me` | — | `{user:User}` |
| PUT | `/api/console/me/password` | `{old, password}` | `{ok:true}` / 400 |
| GET | `/api/console/setup` | — | `{ok, needs_setup, web_setup_enabled, allow_registration}` |
| POST | `/api/console/setup` | `{username, password, setup_token, display_name?}` | 空库且部署初始化密钥有效时创建首个管理员并登录，成功 `{ok:true, user}`；`display_name` 可选（默认 username，≤64）。错误：403 `系统已初始化`、403 `需要有效的部署初始化密钥`、400 `用户名或密码格式错误`、400 `用户名长度需在 3~50 位之间，密码至少 8 位`、密码强度问题；限流 `SETUP_MAX_PER_HOUR`（默认 10/小时）→ 429 `尝试次数过多，请稍后再试` |
| POST | `/api/console/register` | `{username, password}` | 自助注册；受「允许注册」开关控制，关闭时 400 `当前未开放注册，请联系管理员`；空库 400 `系统尚未初始化，请先创建管理员`；用户名 3~50、密码≥8 且通过密码强度校验；成功创建并自动登录，返回 `{ok:true, user}`；字段级校验错误带 `field: "username" \\| "password"`（`用户名长度需在 3~50 位之间`、`密码至少 8 位`、`用户名已存在`）；限流 `REGISTER_MAX_PER_HOUR`（默认 10/小时）→ 429 `该网络注册次数已达上限，请稍后再试或联系管理员` |
| GET | `/api/console/login-options` | — | **匿名可读**；`{ok:true, providers:[{op, name, type}]}`，登录页据此渲染第三方登录按钮（`type` 取 `oidc`/`github`/`google`，用于挑图标与配色；只给 op、显示名与类型，不含 issuer/密钥；配置不完整或已停用的登录方式不会返回） |
| GET | `/api/oidc/console/auth?op=<op>&next=/web/` | — | **匿名可读**；控制台第三方登录入口，302 跳转到提供方；成功后由 `/api/oidc/callback` 建立会话并 302 回 `/console/`（若 `next=/web/` 则直达网页远控，其他外部地址忽略） |
| GET | `/api/console/settings` | — | `{ok, allow_registration, is_admin}`；管理员额外带 `oidc:{enabled, providers:[Provider], redirect_uri}`（登录用户可读） |
| GET | `/api/console/version` | — | `{ok, version, latest, update_available, release_url, error}`；GitHub 查询结果缓存 10 分钟，网络失败时 `error` 有值但不影响其它功能 |
| PUT | `/api/console/settings` | `{allow_registration: bool, oidc?: {...}}` | 管理员开关注册 / 保存第三方登录方式（POST 同义）；非管理员 403 `需要管理员权限`；成功 `{ok:true, allow_registration, oidc}`；校验文案见下文 |

`User` = `{id, username, display_name, email, avatar, note, is_admin, is_active, status}`

参数校验失败时，错误响应可能额外带 `field`（目前注册接口为 `username` 或 `password`），前端据此把错误显示在对应输入框并聚焦；不带 `field` 的错误按表单级错误展示。

`Provider` = `{op, name, type, issuer, client_id, scopes, auto_register, pkce_enable, enabled, has_secret, sort}`
（`client_secret` 永不回传，只用 `has_secret` 表示是否已保存；`type` ∈ `oidc`/`google`/`github`）

### 第三方登录配置

`PUT /api/console/settings` 的 `oidc` 段有两种写法：

- 新版（推荐）：`{"oidc": {"providers": [ {op, name?, type?, issuer?, client_id, client_secret?, scopes?, auto_register?, pkce_enable?, enabled?, sort?, clear_secret?}, ... ]}}`
  —— **整表同步**：列表里没有的登录方式会被删除；`client_secret` 留空表示不修改，`clear_secret: true` 表示清空。
- 旧版（兼容）：`{"oidc": {"issuer": ..., "client_id": ..., "client_secret": ..., "label": ...}}`，仅在数据库没有任何 `providers` 时作为回退生效。

校验失败返回 400 + `{ok:false, msg}`，文案：`allow_registration 必须是布尔值`、`oidc 必须是对象`、`oidc.providers 必须是数组`、
`每个登录方式必须是对象`、`登录方式缺少 op`、`登录方式 op 重复：<op>`、
`登录方式 op 只能包含字母、数字、下划线和短横线：<op>`、`不支持的登录类型：<type>`、
`<op> 的 issuer 非法：<原因>`（原因取自 SSRF 校验：`OIDC 地址非法`、`OIDC 地址必须使用 HTTPS`、`OIDC 地址不能包含用户名或密码`、`OIDC 地址缺少主机名`、`OIDC 地址不允许指向内网或保留地址`、`OIDC 主机地址非法：…`；仅 `DEBUG=1` 时本机回环地址可用 `http://`）、`<op> 缺少 issuer`、`<op> 缺少 client_id`、`<op> 缺少 client_secret`；旧版单 IdP 字段非法时为 `OIDC issuer 非法：…`；没有任何可更新字段时 `没有可更新的设置`。

`op` 是账号绑定的键，保存后不应再改（控制台对已保存的记录禁用了该输入框）；
提交列表里没有的登录方式会被删除，`providers: []` 等于清空全部配置。

### 控制台第三方登录

登录页除了账号密码，还会用 `GET /api/console/login-options` 拉取可用的第三方登录方式，
每个按钮直接跳转 `GET /api/oidc/console/auth?op=<op>`。这条链路与客户端共用同一份
provider 配置和 `OidcLogin` 状态表，区别只有两点：

- 回调基址取浏览器当前访问的域名（两路都取请求 Host，受 `ALLOWED_HOSTS` 约束，不采用客户端上报的 `apiDomain`；显式配置 `OIDC_REDIRECT_URI` 时优先）；
- 成功后建立控制台 Session 并 302 回 `/console/`，**不签发** RustDesk 客户端令牌。

安全约束与客户端一致：state 5 分钟过期且一次性使用、按 IP 限流、停用账号拒绝登录；
控制台流程额外把 state 绑定到 HttpOnly 的 `oidc_console_state` cookie，回调不匹配直接 400；
**自动建号还要求「允许注册」开关为开**，管理员关闭注册后第三方授权只能登录已有账号。


## 用户（仅管理员）

| 方法 | 路径 | 请求 |
|---|---|---|
| GET | `/api/console/users?current&pageSize&keyword` | → `{total,list:[User & {device_count}]}` |
| POST | `/api/console/users` | `{username, password, display_name?, email?, note?, is_admin?, is_active?}` |
| GET | `/api/console/users/<id>` | → `{user: User & {device_count}}` |
| PUT | `/api/console/users/<id>` | `{display_name?, email?, note?, is_admin?, is_active?, password?}`（**不改 username**；`password` 空则不改，非空需 ≥8 且过强度校验）。不能取消自己的管理员权限（400 `不能取消自己的管理员权限`）、不能禁用自己的账号（400 `不能禁用自己的账号`）；改密或禁用会删除该用户的全部客户端令牌 |
| DELETE | `/api/console/users/<id>` | 禁止删除自己；返回 `{ok:true}` |

## 设备

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/console/devices?current&pageSize&keyword&status&user_id` | `status`: `online`/`offline`/空；→ `{total,list:[Device]}` |
| PUT | `/api/console/devices/<rid>/owner` | 管理员：`{user_id}` 绑定设备归属；`user_id=null` 解除 |
| DELETE | `/api/console/devices/<rid>/owner` | 管理员：解除设备归属 |

`Device` = `{rid, hostname, username, os, cpu, memory, version, update_time, online:bool, owner, owner_id}`
在线判定：`update_time` 在 `DEVICE_ONLINE_SECONDS`（默认 300 秒）内。

设备归属来源：默认由管理员通过上面的 PUT 分配/改派；解绑、改派或删除用户时会吊销该设备的客户端令牌。`AUTO_BIND_ON_LOGIN=1` 可恢复客户端首次登录自动绑定（仅当 rid 已上报 `sysinfo`、UUID 匹配且尚无归属），但匿名 `sysinfo` 可被伪造，存在预占风险。普通用户可查询管理员分配给自己的设备及关联日志，不能修改归属。地址簿联系人只提供联系记录。

## 地址簿

| 方法 | 路径 | 请求/说明 |
|---|---|---|
| GET | `/api/console/addressbooks` | → `{total,list:[Ab]}`（普通用户只看自己拥有的 + 被显式授权成员的共享簿） |
| GET | `/api/console/addressbooks/<guid>` | → `{addressbook: Ab}`（不含 `permission`）；需要可读权限 |
| POST | `/api/console/addressbooks` | `{name, note?, rule?}` 管理员可带 `owner_id`；成功 `{ok:true, guid}` |
| PUT | `/api/console/addressbooks/<guid>` | `{name?, note?, rule?}`；需要完全控制权限（level 3）；个人簿不能改名（400 `个人地址簿的名称由客户端固定显示为「我的地址簿」，不能修改；如需自定义名称请新建共享地址簿`） |
| DELETE | `/api/console/addressbooks/<guid>` | 需要完全控制权限（level 3）；个人簿不能删除（400 `个人地址簿不能删除`） |
| GET | `/api/console/addressbooks/<guid>/peers?keyword` | → `{total,list:[AbPeer]}` |
| POST | `/api/console/addressbooks/<guid>/peers` | `{id, alias?, username?, hostname?, platform?, tags?:[], note?}` |
| PUT | `/api/console/addressbooks/<guid>/peers/<rid>` | 同上（不含 id） |
| DELETE | `/api/console/addressbooks/<guid>/peers` | `{ids:[rid,...]}` |
| GET | `/api/console/addressbooks/<guid>/tags` | → `{total,list:[{name,color}]}` |
| POST | `/api/console/addressbooks/<guid>/tags` | `{name,color}` |
| PUT | `/api/console/addressbooks/<guid>/tags/<name>` | `{new_name?, color?}` |
| DELETE | `/api/console/addressbooks/<guid>/tags` | `{names:[...]}` |
| GET | `/api/console/addressbooks/<guid>/members` | 共享簿成员与可添加用户；需要完全控制权限，个人簿返回 400；响应 `{members:[{user_id,username,display_name,permission}], users:[{id,username,display_name}]}` |
| POST | `/api/console/addressbooks/<guid>/members` | `{user_id, permission?: 1|2|3}`；新增或更新成员权限 |
| DELETE | `/api/console/addressbooks/<guid>/members` | `{user_ids:[...]}`；移除成员 |

`Ab` = `{guid, name, owner, owner_id, rule, is_personal, note, peer_count, updated_at}`（列表接口另在每项上拼 `permission`；详情接口不含）
`AbPeer` = `{id, alias, username, hostname, platform, tags:[], note, has_password}`（共享簿只回是否已设连接密码，不回明文；POST/PUT 可传 `password` 保存连接密码）
`rule` 语义：`0` 私有、`1` 只读共享、`2` 读写共享、`3` 完全控制。共享地址簿只对所有者、管理员和显式成员可见；成员有效权限为 `min(成员 permission, rule)`，不会超过地址簿规则。属主/管理员在客户端固定下发 `rule=2`（其他成员 `min(2, 有效权限)`），便于客户端写入；`rule=0` 的共享簿对其他人不可见。地址簿 `name` 按属主唯一（同一属主下重名、或无属主的全局名重名返回 400），因为客户端按名称合并地址簿。

`color` 为 **32 位 ARGB 整数**（与客户端 Flutter `Color.value` 一致，例如青色 `0xFF00BCD4`）。控制台只接受 ARGB 或 0–11 旧调色板下标，后端会自动归一化；前端色板与客户端 `str2color2` 的 12 色一致。

## 设备分组

| 方法 | 路径 | 请求/说明 |
|---|---|---|
| GET | `/api/console/groups` | → `{total,list:[{guid,name,owner,owner_id,member_count,note}]}` |
| GET | `/api/console/groups/<guid>` | → `{group:{guid,name,owner,owner_id,member_count,note}}`（仅属主；非管理员列表可见自己拥有的 + `owner` 为空的分组，但详情/成员要求 `owner_id == 自己`） |
| POST | `/api/console/groups` | `{name, note?, owner_id?}`（`owner_id` 仅管理员可带） |
| PUT | `/api/console/groups/<guid>` | `{name?, note?}` |
| DELETE | `/api/console/groups/<guid>` | — |
| GET | `/api/console/groups/<guid>/members` | → `{total,list:[{rid,alias,hostname}]}` |
| POST | `/api/console/groups/<guid>/members` | `{rids:[...]}` |
| DELETE | `/api/console/groups/<guid>/members` | `{rids:[...]}` |

## 日志

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/console/logs/conn?current&pageSize&keyword&start&end` | → `{total,list:[{id,from_ip,from_id,from_hostname,from_alias,from_remark,rid,hostname,alias,remark,conn_start,conn_end,duration,note}]}` |
| GET | `/api/console/logs/file?current&pageSize&keyword` | → `{total,list:[{id,file,remote_id,user_id,user_ip,filesize,direction,logged_at}]}` |

`start`/`end` 接受 `YYYY-MM-DD` 或完整日期时间（带时区会转到 +08:00；`end` 只给日期时补到 23:59:59）。`keyword` 仅匹配连接日志的 `from_ip`/`from_id`/`rid`/`note`。

连接日志的 `from_hostname`/`hostname` 依次取最新设备上报的主机名、地址簿联系人的主机名、旧版设备别名表的主机名；`alias` 优先取当前用户可见地址簿中的别名（无可用地址簿时回退旧版别名），`remark` 取地址簿的备注。`from_alias`/`alias`、`from_hostname`/`hostname`、`from_remark`/`remark` 分别对应发起方与目标设备；无权限或字段缺失时返回空字符串。

## 概览

`GET /api/console/stats` → 
```json
{"devices":{"total":12,"online":3},"users":{"total":4,"active":4},
 "addressbooks":{"total":5,"peers":20},
 "logs":{"conn_today":8,"file_today":1}}
```

## 前端工程约定

- 在 `frontend/` 下运行 `npm run build`，产物写入 `static/console/`。
- 依赖：`vue@3`、`vue-router@4`、`tdesign-vue-next`、`tdesign-icons-vue-next`、`vite`、`@vitejs/plugin-vue`
- 开发代理：`/api` → `http://127.0.0.1:21114`
- 路由：`/console/` 用 hash 路由（`createWebHashHistory`），避免 Django 端 404
- 页面：登录（双栏布局）、概览（KPI + 最近连接 + 在线设备速览）、设备（含硬件详情抽屉）、地址簿（主从：左筛选分组列表 + 右联系人/标签）、分组、用户、连接日志、文件日志、个人设置（分标签页）
- 外观与多语言：支持浅色 / 深色 / 跟随系统主题（`theme-mode`）与简体中文 / English 实时切换（联动 TDesign `ConfigProvider`）
- 统一处理 401 → 跳登录页；403 → `MessagePlugin.error(...)`
