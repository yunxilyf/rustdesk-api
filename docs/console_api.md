# 控制台 API 契约（/api/console）

前端：Vue 3 + Vite + TDesign Vue Next，产物部署在 `/console/`。
认证：Django Session Cookie（`sessionid`），所有请求 `credentials: 'include'`，JSON body。
未登录统一返回 **401** `{"ok": false, "msg": "未登录"}`。
权限：`is_admin=true` 为管理员；普通用户只能看自己的数据（后端按 rids 过滤：`RustDeskPeer.uid` 绑定 + 个人地址簿联系人 + `rule>0` 共享地址簿联系人），访问管理接口返回 **403** `{"ok": false, "msg": "无权限"}`。

通用列表响应：`{"total": <int>, "list": [ ... ]}`；分页参数 `current`（从 1 开始）、`pageSize`（默认 20）。
时间格式：`YYYY-MM-DD HH:MM:SS`；布尔字段用 true/false。

## 认证

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| PATCH | `/api/console/me` | 本人修改 `display_name` / `email`（邮箱仅备注） |
| POST | `/api/console/login` | `{username, password}` | `{ok:true, user:User}`；失败 400 `{ok:false,msg}` |
| POST | `/api/console/logout` | — | `{ok:true}`；同时撤销当前会话对应的 Web 端令牌并通过跨标签页通知断开正在进行的网页远控 |
| GET | `/api/console/me` | — | `{user:User}` |
| PUT | `/api/console/me/password` | `{old, password}` | `{ok:true}` / 400 |
| GET | `/api/console/setup` | — | `{ok, needs_setup, web_setup_enabled, allow_registration}` |
| POST | `/api/console/setup` | `{username, password, setup_token}` | 空库且部署初始化密钥有效时创建首个管理员并登录 |
| POST | `/api/console/register` | `{username, password}` | 自助注册；受「允许注册」开关控制，关闭时返回 `{ok:false}`；用户名 3~50、密码≥8 |
| GET | `/api/console/login-options` | — | **匿名可读**；`{ok:true, providers:[{op, name, type}]}`，登录页据此渲染第三方登录按钮（`type` 取 `oidc`/`github`/`google`，用于挑图标与配色；只给 op、显示名与类型，不含 issuer/密钥；配置不完整或已停用的登录方式不会返回） |
| GET | `/api/oidc/console/auth?op=<op>&next=/web/` | — | **匿名可读**；控制台第三方登录入口，302 跳转到提供方；成功后由 `/api/oidc/callback` 建立会话并 302 回 `/console/`（若 `next=/web/` 则直达网页远控，其他外部地址忽略） |
| GET | `/api/console/settings` | — | `{ok, allow_registration, is_admin}`；管理员额外带 `oidc:{enabled, providers:[Provider], redirect_uri}`（登录用户可读） |
| GET | `/api/console/version` | — | `{ok, version, latest, update_available, release_url, error}`；GitHub 查询结果缓存 10 分钟，网络失败时 `error` 有值但不影响其它功能 |
| PUT | `/api/console/settings` | `{allow_registration: bool, oidc?: {...}}` | 管理员开关注册 / 保存第三方登录方式；非管理员 403 |

`User` = `{id, username, display_name, email, avatar, note, is_admin, is_active, status}`

`Provider` = `{op, name, type, issuer, client_id, scopes, auto_register, pkce_enable, enabled, has_secret}`
（`client_secret` 永不回传，只用 `has_secret` 表示是否已保存；`type` ∈ `oidc`/`google`/`github`）

### 第三方登录配置

`PUT /api/console/settings` 的 `oidc` 段有两种写法：

- 新版（推荐）：`{"oidc": {"providers": [ {op, name?, type?, issuer?, client_id, client_secret?, scopes?, auto_register?, pkce_enable?, enabled?, sort?, clear_secret?}, ... ]}}`
  —— **整表同步**：列表里没有的登录方式会被删除；`client_secret` 留空表示不修改，`clear_secret: true` 表示清空。
- 旧版（兼容）：`{"oidc": {"issuer": ..., "client_id": ..., "client_secret": ..., "label": ...}}`，仅在数据库没有任何 `providers` 时作为回退生效。

校验失败返回 400 + `{ok:false, msg}`，文案：`oidc.providers 必须是数组`、
`每个登录方式必须是对象`、`登录方式缺少 op`、`登录方式 op 重复：<op>`、
`登录方式 op 只能包含字母、数字、下划线和短横线：<op>`、`不支持的登录类型：<type>`、
`issuer 必须是 HTTPS 地址`（仅 `DEBUG=1` 时本机回环地址可用 `http://`）、`<op> 缺少 issuer`、`<op> 缺少 client_id`、`<op> 缺少 client_secret`。

`op` 是账号绑定的键，保存后不应再改（控制台对已保存的记录禁用了该输入框）；
提交列表里没有的登录方式会被删除，`providers: []` 等于清空全部配置。

### 控制台第三方登录

登录页除了账号密码，还会用 `GET /api/console/login-options` 拉取可用的第三方登录方式，
每个按钮直接跳转 `GET /api/oidc/console/auth?op=<op>`。这条链路与客户端共用同一份
provider 配置和 `OidcLogin` 状态表，区别只有两点：

- 回调基址取浏览器当前访问的域名（客户端则取上报的 `apiDomain`）；
- 成功后建立控制台 Session 并 302 回 `/console/`，**不签发** RustDesk 客户端令牌。

安全约束与客户端一致：state 5 分钟过期且一次性使用、按 IP 限流、停用账号拒绝登录；
控制台流程额外把 state 绑定到 HttpOnly 的 `oidc_console_state` cookie，回调不匹配直接 400；
**自动建号还要求「允许注册」开关为开**，管理员关闭注册后第三方授权只能登录已有账号。


## 用户（仅管理员）

| 方法 | 路径 | 请求 |
|---|---|---|
| GET | `/api/console/users?current&pageSize&keyword` | → `{total,list:[User & {device_count}]}` |
| POST | `/api/console/users` | `{username, password, display_name?, email?, note?, is_admin?, is_active?}` |
| PUT | `/api/console/users/<id>` | 同上字段（`password` 可选，空则不改） |
| DELETE | `/api/console/users/<id>` | 禁止删除自己；返回 `{ok:true}` |

## 设备

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/console/devices?current&pageSize&keyword&status&user_id` | `status`: `online`/`offline`/空；→ `{total,list:[Device]}` |
| PUT | `/api/console/devices/<rid>/owner` | 管理员：`{user_id}` 绑定设备归属；`user_id=null` 解除 |
| DELETE | `/api/console/devices/<rid>/owner` | 管理员：解除设备归属 |

`Device` = `{rid, hostname, username, os, cpu, memory, version, update_time, online:bool, owner, owner_id}`
在线判定：`update_time` 在 `DEVICE_ONLINE_SECONDS`（默认 300 秒）内。

设备归属来源：管理员通过上面的 PUT 分配/改派，或客户端首次登录时自动绑定（仅当 rid 已上报 `sysinfo`、UUID 匹配且尚无归属；已有归属不覆盖）。普通用户可查询管理员分配给自己的设备及关联日志，不能修改归属。地址簿联系人只提供联系记录。

## 地址簿

| 方法 | 路径 | 请求/说明 |
|---|---|---|
| GET | `/api/console/addressbooks` | → `{total,list:[Ab]}`（普通用户只看自己拥有的 + rule>0 共享的） |
| POST | `/api/console/addressbooks` | `{name, note?, rule?}` 管理员可带 `owner_id` |
| PUT | `/api/console/addressbooks/<guid>` | `{name?, note?, rule?}` |
| DELETE | `/api/console/addressbooks/<guid>` | — |
| GET | `/api/console/addressbooks/<guid>/peers?keyword` | → `{total,list:[AbPeer]}` |
| POST | `/api/console/addressbooks/<guid>/peers` | `{id, alias?, username?, hostname?, platform?, tags?:[], note?}` |
| PUT | `/api/console/addressbooks/<guid>/peers/<rid>` | 同上（不含 id） |
| DELETE | `/api/console/addressbooks/<guid>/peers` | `{ids:[rid,...]}` |
| GET | `/api/console/addressbooks/<guid>/tags` | → `{total,list:[{name,color}]}` |
| POST | `/api/console/addressbooks/<guid>/tags` | `{name,color}` |
| PUT | `/api/console/addressbooks/<guid>/tags/<name>` | `{new_name?, color?}` |
| DELETE | `/api/console/addressbooks/<guid>/tags` | `{names:[...]}` |

`Ab` = `{guid, name, owner, owner_id, rule, is_personal, note, peer_count, updated_at}`
`AbPeer` = `{id, alias, username, hostname, platform, tags:[], note}`
`rule` 语义（同时决定客户端可见性）：`0` 私有（只有属主在客户端可见，且按可读写下发）、`1` 只读共享、`2` 读写共享、`3` 完全控制。控制台里属主自己创建的地址簿即使 `rule=0` 也会出现在客户端的地址簿下拉列表里（接口 `/api/ab/shared/profiles` 会包含 `owner=当前用户` 的非个人地址簿，并把 return 的 rule 提升为 2，客户端据此允许增删联系人）；其他人的地址簿只有 `rule>0` 才可见。地址簿 `name` 全局唯一（重名返回 400），因为客户端按名称合并地址簿。

`color` 为 **32 位 ARGB 整数**（与客户端 Flutter `Color.value` 一致，例如青色 `0xFF00BCD4`）。控制台只接受 ARGB 或 0–11 旧调色板下标，后端会自动归一化；前端色板与客户端 `str2color2` 的 12 色一致。

## 设备分组

| 方法 | 路径 | 请求/说明 |
|---|---|---|
| GET | `/api/console/groups` | → `{total,list:[{guid,name,owner,owner_id,member_count,note}]}` |
| POST | `/api/console/groups` | `{name, note?}` |
| PUT | `/api/console/groups/<guid>` | `{name?, note?}` |
| DELETE | `/api/console/groups/<guid>` | — |
| GET | `/api/console/groups/<guid>/members` | → `{total,list:[{rid,alias,hostname}]}` |
| POST | `/api/console/groups/<guid>/members` | `{rids:[...]}` |
| DELETE | `/api/console/groups/<guid>/members` | `{rids:[...]}` |

## 日志

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/console/logs/conn?current&pageSize&keyword&start&end` | → `{total,list:[{id,from_ip,from_id,from_alias,rid,alias,conn_start,conn_end,duration,note}]}` |
| GET | `/api/console/logs/file?current&pageSize&keyword` | → `{total,list:[{id,file,remote_id,user_id,user_ip,filesize,direction,logged_at}]}` |

`start`/`end` 为 `YYYY-MM-DD`。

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
