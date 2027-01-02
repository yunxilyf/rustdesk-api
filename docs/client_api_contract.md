# RustDesk 客户端 API 契约（1.5.5）

基线：客户端 `c8fcee54fa301850cbe22190e0c2dc38ba4f67bf`（RustDesk 1.5.5，Flutter 1.5.5+73）。

与 1.5.3 基线相比，1.5.5 客户端对 API server 的请求路径、方法、请求体字段与成功判据没有变化；仅有两处行为差异：心跳的空闲间隔改由客户端选项 `api-idle-heartbeat-interval-seconds` 控制（15–300 秒，默认 15 秒，服务端无需改动），以及心跳请求的 `options` 里不再携带 `preset-address-book-password`（`/api/sysinfo` 的 `preset-*` 字段仍按原契约处理）。
本文是 api-server 的兼容性依据：**方法、路径、成功响应的字节形态**都必须与客户端源码一致，否则客户端会静默判失败。

## 三个最容易踩的坑

1. **成功正文有字节级要求**
   - `POST /api/sysinfo` 只能返回纯文本 `SYSINFO_UPDATED`（无引号、无换行）；`ID_NOT_FOUND` 表示设备未登记，客户端下次心跳重试。
   - 新版地址簿的所有写操作（`/api/ab/peer/*`、`/api/ab/tag/*`）必须返回 **HTTP 200 + 空正文**；返回 `{}` 或 `{"code":0}` 会被判为失败。
   - `/api/audit/conn|file|alarm` 要求 **2xx + 空正文**，非空正文会触发最多 3 次重试。
   - `/api/device-group/accessible`、`/api/users`、`/api/peers` 必须返回 `{total, data}`；缺少 `total` 时客户端整页丢弃（列表静默为空）。
2. **路由方法按客户端源码调用**：`login-options` 是 GET，`sysinfo_ver` 是 POST，新版地址簿 peers/tags 查询是 POST，更新是 PUT，删除是带 JSON 数组 body 的 DELETE（这两个路径不限制请求方法）。
3 代际差异：旧版地址簿 `GET/POST /api/ab` 里 `data`、`tag_colors` 是**嵌套 JSON 字符串**；新版是 `total`+`data` 数组。

## 组件与端口边界

本仓库只实现 **API server**（HTTP，默认 21114），不代理 RustDesk 的 rendezvous / relay 流量：

| 组件 | 端口 | 协议 | 作用 |
|---|---|---|---|
| API server | 21114/tcp | HTTP | 本仓库：登录、地址簿、心跳、审计、控制台 |
| hbbs | 21115/tcp | TCP | NAT 类型测试 |
| hbbs | 21116/tcp + udp | TCP/UDP | ID 注册与心跳（rendezvous） |
| hbbr | 21117/tcp | TCP | 中继转发 |
| hbbs | 21118/tcp | WebSocket | Web 客户端信令 |
| hbbr | 21119/tcp | WebSocket | Web 客户端中继 |

hbbs / hbbr 是二进制协议和 WebSocket 服务，**不提供 HTTP API**，客户端也不会向它们发送 `/api/*` 请求；因此客户端 API 契约只需覆盖 21114 上的端点。

## 认证

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/login` | `username,password,id,uuid,autoLogin,type,verificationCode?,tfaCode?,secret?,deviceInfo` | `{access_token,type:"access_token",user:{name,display_name,avatar,email,note,verifier,status,is_admin}}` |
| POST | `/api/logout` | Bearer，`{id,uuid}` | 任意 JSON（客户端忽略正文）；当退出的令牌绑定当前浏览器控制台会话（Web 客户端）时，会同步退出控制台 Session |
| POST | `/api/currentUser` | Bearer，`{id,uuid}` | 顶层 User 对象（`name` 必需）；400/401 清空本地登录 |
| GET | `/api/login-options` | 无认证 | **JSON 字符串数组**；`OIDC_CLIENT_FLOW=0`（默认）或没有启用的第三方登录时返回 `[]`；显式开启客户端第三方登录后首项为 `common-oidc/<json>`（完整按钮列表 `[{"name":"<按钮名称>"}, ...]`），其后每个 `oidc/<op>` 兼容旧客户端 |
| HEAD | `/api/login-options` | 无认证 | 仅用于 TLS 连通性探测 |
| POST | `/api/oidc/auth` | `{op,id,uuid,deviceInfo,apiDomain}`（只读 `op`/`id`，`uuid` 仅保存用于匹配；`deviceInfo`、`apiDomain` 被忽略，回调基址取请求 Host，`OIDC_REDIRECT_URI` 优先） | `{code,url}`；`op` 为按钮名称或提供方标识，`code` 为待轮询的 state，`url` 为提供方授权地址（OIDC/Google 含 PKCE）。未配置/未知 op/配置不全/客户端流程关闭时返回 200 + `{error}` |
| GET | `/api/oidc/auth-query?code&id&uuid` | 无认证 | 未完成或客户端流程关闭时 `{"error":"No authed oidc is found"}`（客户端靠该子串继续轮询）；成功后返回 `{access_token,type:"access_token",tfa_type:"",secret:"",user:{...info:{}}}`，且只可领取一次。轮询来源 IP 必须与发起时相同，不一致会删除该登录记录并返回固定错误（防止转发链接盗取令牌） |

设备归属：默认由管理员在控制台分配；匿名 `sysinfo` 上报的未归属设备不会仅凭 `POST /api/login` 自动绑定（`AUTO_BIND_ON_LOGIN=1` 可恢复旧行为，但存在被预占风险）。管理员解绑或改派设备时会吊销该设备的所有客户端令牌。
**已知限制**：旧客户端首次上报 `sysinfo` 不带 Bearer，且 UUID 变化必须经管理员确认，因此匿名请求仍可提前创建未归属设备记录并造成该 RID 的拒绝服务；服务端通过匿名接口限流降低风险，但无法在兼容官方客户端的前提下完全消除，管理员不应仅凭未归属记录分配设备。

匿名入口保护：`/api/sysinfo`（`SYSTEMINFO_RATE_LIMIT`，默认 300/分钟）、`/api/heartbeat`（`HEARTBEAT_RATE_LIMIT`，默认 600/分钟）、`/api/audit*`（`AUDIT_RATE_LIMIT`，默认 300/分钟）和 OIDC 登录发起（`/api/oidc/auth`、`/api/oidc/console/auth`，`OIDC_MAX_PER_HOUR`，默认 60/小时；`/api/oidc/auth-query` 不限流）按来源 IP 限流。超限统一返回 HTTP 429：`/api/sysinfo` 为纯文本 `TOO_MANY_REQUESTS`，其余为 `{"error":"..."}`；429 不适用上面的 200 错误约定。上限设为 `0` 可关闭对应限流。

**Token 生命周期**：`access_token` 默认 30 天（`TOKEN_TTL_SECONDS`），服务端记在 `expires_at`；过期或 `expires_at IS NULL` 的 token 一律拒绝，迁移会把旧库中的 NULL 回填为创建时间，不会永久有效；任意带 Bearer 的客户端请求或匹配 `rid+uuid` 的心跳在剩余不足 24 小时（`HEARTBEAT_TOKEN_REFRESH_SECONDS`）时自动续满，因此正常使用的客户端不会掉登录，只有连续离线超过 30 天才需要重新登录。滑动续期不会超过绝对有效期（`TOKEN_ABSOLUTE_TTL_SECONDS`，默认 90 天，自签发起算）：到期后即使在线也必须重新登录；同一设备重新登录会签发新令牌并重置签发时间。

## 地址簿（两代协议）

### 旧版（≤1.4.x / Sciter）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/ab` | `{updated_at, data:"<json 字符串>"}`，内层 `{tags:[],peers:[{id,username,hostname,alias,platform,tags,hash}],tag_colors:"<json 字符串>"}`；`data` 原文为 `null` 时清空列表 |
| POST | `/api/ab` | `{data:"<完整快照 json>"}`；200 + 空正文/`null`/无 `error` 的 JSON 均算成功 |
| POST | `/api/ab/get` | Sciter 专用，等价 GET |

### 新版（1.5.x 多地址簿）

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/ab/personal` | Bearer，空 body | `{guid,name,owner,note,info,rule}`；**404 时客户端回退旧版协议** |
| POST | `/api/ab/settings` | Bearer，空 body | 恒 200 `{max_peer_one_ab:int}`（0=不限） |
| POST | `/api/ab/shared/profiles?current&pageSize` | Bearer | `{total,data:[{guid,name,owner,note,info,rule}]}`，rule: 1 只读 / 2 读写 / 3 完全控制；只返回**本人拥有的**或**被显式授权成员**且 `rule>0` 的共享簿；管理员/属主固定下发 `rule=2`，其他成员 `min(2, 有效权限)`，便于客户端写入 |
| POST | `/api/ab/peers?current&pageSize&ab=<guid>` | Bearer | `{total,data:[Peer]}` |
| POST | `/api/ab/tags/<guid>` | Bearer | **顶层数组** `[{name,color:int}]`（color 必须是 int） |
| POST | `/api/ab/peer/add/<guid>` | 单个 Peer 对象 | 200 空正文 |
| PUT | `/api/ab/peer/update/<guid>` | `{id, tags/alias/note/hash/password/...}` | 200 空正文 |
| DELETE | `/api/ab/peer/<guid>` | `["id1","id2"]` | 200 空正文 |
| POST | `/api/ab/tag/add/<guid>` | `{name,color}` | 200 空正文 |
| PUT | `/api/ab/tag/rename/<guid>` | `{old,new}` | 200 空正文 |
| PUT | `/api/ab/tag/update/<guid>` | `{name,color}` | 200 空正文 |
| DELETE | `/api/ab/tag/<guid>` | `["tag1"]` | 200 空正文 |

Peer 字段：`id,hash,password,username,hostname,platform,alias,tags[],note,loginName,device_group_name,forceAlwaysRelay("true"/"false"),rdpPort,rdpUsername,same_server`。

注意：`GET /api/peers` 里的 `loginName` 必须是 **API 账号名**（客户端设备分组页 `peers_view.dart:591` 用 `peer.loginName == 选中用户` 过滤，为空会导致选中用户后设备列表空白）；同一 rid 出现在多个地址簿时只返回一条；非管理员不返回未归属设备。
别名：客户端 `PeerPayload.toPeer()`（hbbs.dart:93）不映射 `alias`，卡片标题只拼 `info.username@info.device_name`；本接口别名只放在顶层 `alias`，`info` 仍是「用户名@主机名」，不做替换。

图标：客户端 `getPlatformImage(peer.platform)` 只认 `Windows/Linux/Mac OS/Android`，`platform` 为空时不画系统图标。旧版地址簿只上报 `hash`，`platform/hostname` 常为空，服务端会用最近一次 sysinfo 的 `os/hostname/username` 兜底：`Windows*→Windows`、`*mac*/darwin→Mac OS`、`*linux*/ubuntu/debian/centos/...→Linux`、`*android*→Android`。

## 用户 / 设备 / 分组

| 方法 | 路径 | 成功响应 |
|---|---|---|
| GET | `/api/users?current&pageSize&accessible&status=1` | `{total,data:[User]}`；普通用户仅能看到自己及可访问的共享地址簿属主，且 `email/note/verifier` 为空、`is_admin=false`；管理员看到完整字段 |
| GET | `/api/peers?current&pageSize&accessible&status=1` | `{total,data:[PeerPayload]}`，组页面读 `info.{username,device_name,os}` |
| GET | `/api/device-group/accessible?current&pageSize` | `{total,data:[{guid,name,note}]}`；只返回 `owner` 为当前用户的分组 |

## 系统信息与心跳

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/sysinfo` | `id,uuid,version,cpu,memory,os,hostname,username` 及 `preset-*` 可选字段 | 纯文本 `SYSINFO_UPDATED`；标识无效时返回 `ID_NOT_FOUND`。`preset-*` 默认只读（`SYSINFO_ALLOW_PRESETS=1` 才处理，且设备必须已归属并匹配 UUID）。更换已登记设备的 UUID 需要管理员开启重新登记窗口，窗口内上报的新 UUID 只记为待确认，管理员在后台确认后才生效 |
| POST | `/api/sysinfo_ver` | 空 body | 任意文本（不透明版本号，与本地不同则重传 sysinfo） |
| POST | `/api/heartbeat` | `{id,uuid,ver:i64,conns?:[i32],modified_at:i64}`（服务端只读 `id`/`uuid`） | 只有两种：设备不存在或 UUID 不匹配 → `{"sysinfo": true}`（仅键存在就重传，禁止乱给）；否则 `{"data":"在线"}`。不返回 `disconnect`/`strategy`/`modified_at`（见「本仓库实现状态」） |

心跳仅更新已登记且 UUID 匹配的设备。新设备或 UUID 不匹配时返回 `sysinfo` 键，提示客户端提交设备信息。更换已登记设备的 UUID：管理员在设备列表执行「允许重新登记（10 分钟）」，设备再次上报时只登记待确认 UUID，管理员确认后才原子切换；也可以由带有效令牌且具备设备管理权限的请求直接完成。已登记的设备标识用于兼容原生遥测协议，采集端应部署在可信网络。

## 审计

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/audit/conn` | `{id,uuid,conn_id,session_id,nonce, action:"new"/"close"/..., ip, peer:[id,name], type}` | 2xx 空正文 |
| POST | `/api/audit/file` | `{id,uuid,peer_id,conn_id,type,path,is_file,info:"<json 字符串>",nonce}` | 2xx 空正文 |
| POST | `/api/audit/alarm` | `{id,uuid,typ,info:"<json 字符串>",conn_id,nonce}` | 2xx 空正文 |
| PUT | `/api/audit` | Bearer，`{guid,note}`，仅可修改有权访问的记录 | 200 `{"code":1,"data":"ok"}`；记录不可见时 404；非 PUT 405 `请求方式错误！`；400 `无效的审计记录` / `备注最多 500 字符` |
| GET | `/api/audit/conn/active?id&session_id&conn_type` | Bearer | **顶层 JSON 字符串**（ConnLog.id）；无可见活动连接时返回空字符串 `""`（不能是 `null`） |

连接、文件和告警上报要求设备 ID 与登记的 UUID 匹配。连接更新按设备与连接编号限定。

## 其他

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/switch-grant` | `{id,switch_code_verifier,timestamp,signature}` | `{accepted:false,server_time:<unix 秒>}`，当前服务尚未实现签名验证 |
| POST | `/api/record` | 历史录像上传 | 410，服务端上传已停用 |
| POST | `/api/devices/cli` | Bearer，`{id,uuid,user_name?,address_book_name?,device_group_name?,...}` | 空正文（CLI 打印 `Done!`） |
| POST | `/api/devices/deploy` | Bearer，`{id,uuid,pk}`；普通用户仅登记当前令牌对应设备 | `{result:"OK"}` / `ID_TAKEN` / `INVALID_INPUT` / `NOT_ENABLED` |
| GET | `/api/health` | 无认证 | 健康 JSON：默认只返回 `{status}`（`ok`/`degraded`/`error`）；来源为内网地址或带匹配 `X-Health-Token` 头（`HEALTH_TOKEN`）时额外返回 `version`/`database`/`cache`/`cache_backend` 等详情；数据库不可用时 503 |
| 任意 | `/api/user_action` | 旧版页面兼容层（`?action=register` 走旧注册表单 `user/pwd`，密码 8~20 位，返回 `{code,msg}`，429 限流；`logout` 旧登出；`login` 返回 410 `{"code":0,"msg":"旧版登录页已下线，请使用 /console/ 登录。"}`；未知 action 400 `{"code":0,"msg":"unknown action"}`；非 POST 302 `/console/`） | 见左 |

## 网页远控扩展端点

以下端点仅用于内置网页远控（`/web/`），不改变 RustDesk 桌面客户端契约：

| 方法 | 路径 | 认证 | 说明 |
|---|---|---|---|
| POST | `/api/peers/online` | Bearer | 请求 `{ids:[...]}`（最多 500 个，非管理员按可访问地址簿 + 自有设备过滤），按心跳时间与 `DEVICE_ONLINE_SECONDS` 返回 `{onlines:[...], offlines:[...]}`（无输入或过滤后为空时两者均为空数组） |
| GET | `/api/webclient/auth` | 控制台 Session | 供 nginx `auth_request` 与网页端定时探测使用；已登录且启用返回 `204` + `X-Webclient-Session`，否则 `401` |
| GET | `/api/webclient/config.js`（`/web/rd-config.js`） | 控制台 Session | 未登录返回 `401`；已登录返回 `window.RD_CONFIG = {...};`（含 `idServer`/`apiServer`/`relayServer`/`key` 与当前会话绑定的 `accessToken`/`userInfo`/`authCheckUrl`/`loginUrl`/`sessionId`，附带 `Cache-Control: no-store`、`Cross-Origin-Resource-Policy: same-origin`） |

## 本仓库实现状态

- 控制台与客户端共享设备归属和地址簿规则。共享地址簿只对所有者、管理员和被显式添加的成员可见；成员权限 1 只读、2 可修改联系人和标签、3 可重命名/删除地址簿和管理成员，实际权限不会超过地址簿 `rule`。
- 未实现（需要额外数据模型/管理界面，客户端会静默降级）：`strategy` 策略下发（`/api/heartbeat` 响应中的可选字段）、`switch-grant` 的设备签名校验。
- OIDC 登录已实现（授权码 + PKCE），浏览器回调地址为 `/api/oidc/callback`，配置见 `docs/oidc.md`。
- 仓库提供两份后端实现：Django（`api/`）与 Rust（`rust/`），均遵守本契约；Rust 版的实现说明与逐项差异见 `docs/rust_rewrite_plan.md`。
- 回归测试由维护者本地保留（逐条模拟客户端请求），不随仓库分发。
