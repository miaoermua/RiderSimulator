# 接口清单

> 本文是**路由与鉴权的总览**，从代码如实抽取。
> 请求体 / 响应体的字段定义不在此重复——以 `packages/protocol.json` 和源码为准
> （注意该契约存在滞后，见 `docs/实现现状.md` §四）。
>
> 事实来源：`server/src/net/api.rs`（路径常量 40–87 行、`routes()` 339–370 行）、
> `server/src/net/ws.rs`（82–100 行）。最后核实：2026-10-18。

---

## 一、非 `/api` 入口

| 方法 | 路径 | 说明 | 代码位置 |
|---|---|---|---|
| `GET` | `/` | 烽火台控制台。单文件 HTML，由 `include_str!` 编进二进制 | `ws.rs:82,85,98` |
| `GET` | `/ws` | WebSocket 升级。文本帧，JSON，单帧上限 65536 字节 | `ws.rs:41,99` |
| `GET` | `/healthz` | 健康检查 | `ws.rs:43,100` |

控制台产物由 `server/console` 构建后写入 `server/static/console.html`，
**修改控制台源码需重新构建**才会进二进制。

---

## 二、鉴权

HTTP 与 WS 共用一套控制端鉴权（`api.rs:89–126`）：

| 情形 | 行为 |
|---|---|
| 配了 `RIDER_SIM_CONTROL_TOKEN` | 必须带 `Authorization: Bearer <token>`；缺失或不符 → `401 UNAUTHORIZED`（"控制端令牌无效"） |
| 未配 token，且 `RIDER_SIM_ALLOW_CONTROL=true` | 直接放行 |
| 未配 token，且未开 `ALLOW_CONTROL` | `403 CONTROL_DISABLED`（"服务端未开控制端：请设置 RIDER_SIM_CONTROL_TOKEN"） |

WS 侧的控制端令牌写在 `hello` 消息里：`hello.token = "control:<令牌>"`
（见 `server/src/main.rs:15` 与 `packages/protocol.json` 的 `roles`）。

**错误体一律** `{"error":{"code","message"}}`。

---

## 三、`/api` 路由全表

18 条路径，23 个方法-路径组合。说明取自 `api.rs` 中各路径常量的文档注释。

### 观测

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/state` | 读当前世界（控制端视角完整快照） |
| `GET` | `/api/ai` | 读三层 AI 状态 |
| `GET` | `/api/ai/state` | 同上，等价路径，留给只认显式路径的调用方 |

#### `/api/ai` 的 `ai` 状态字段

`GET /api/ai`（以及 `server_info.ai`）返回同一份 AI 状态，由 `app.rs::ai_state()` 拼装。
**绝不含 Key**，只报 `llm_configured` / `llm_base_url` / `llm_model`。除开关、预算、
分层计数器、站点 KPI、否决台账外，动态世界架构新增以下字段（均可向后兼容地缺省）：

- `opportunities[]`：当前决策机会票据。每条含 `id` / `reason` / `label` / `layer`
  / `subject` / `priority` / `created_min` / `expires_min` / `ready_min`
  / `fingerprint` / `attempts` / `context` / `state`。**世界稳定时为空数组**——
  这是「问题驱动而非轮询」的直接观测点。`state` 为 `inflight` 表示票据已随请求进入单飞槽。
- `opportunity_gate`：问题驱动门禁是否开启（默认 true）。关掉时退回旧的纯到点轮询。
- `decisions[]`：决策追踪（新的在前，容量 64）。每条把「触发 → 请求 → 模型 →
  校验 → 执行 → 结局」串起来：`decision_id` / `request_id` / `opportunity_id` /
  `trigger`（触发原因 / 上下文 / 等待时长）、`source` / `model` / `latency_ms`、
  `validated_assignments`（或 `validated_ops`）/ `executed` / `refused` / `dropped`
  / `policies` / `station_ops`、`outcome`。结局包括 `applied` / `validated` /
  `no_op` / `no_action` / `request_failed` / `timed_out` / `cancelled` /
  `execution_failed` / `fallback` / `rejected`。只存摘要，不存完整 prompt / 响应。
  否决会把对应记录的 `outcome` 改成 `rejected`。
- `request`：当前在飞请求详情（`layer` / `request_id` / `decision_id` /
  `opportunity_id` / `deadline_secs`），无则 null。事件型请求（顾客 / 任务裁决）
  没有决策链，后两个 id 为 null。
- `last_error`：骑手层与导演层最近一次失败原因。
- `customer`：顾客对话层的调用 / 失败 / 超时计数（它事件驱动，不在 `layers[]` 的三层轮询里）。

机会由 `app.rs::observe_opportunities` 从确定性模拟状态观察得到：待单 + 空闲骑手（骑手
派单权衡）、积压过线（导演供需失衡）、长时间无世界操作（导演停滞）。状态好转会主动
撤销旧机会；过期机会不再触发。同一问题在 No-op / 已执行后，只要实质状态指纹不变，
就不会再询问；失败类按 2 / 5 分钟有限重试，最多 3 次。Station 没有独立机会：
运力失衡作为 `BrainRequest.station` 随 Rider 请求进入上下文，`station_ops` 共享同一
请求、校验和执行链（限单 / 下线 / 召回即时执行，强派等 tick 二次校验）。

### 调度

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/api/dispatch` | 派单：把**大厅里无主**的单指派给骑手。整批按顺序执行，一条失败不挡后面 |
| `POST` | `/api/reassign` | 改派：把**别人手上还没取到餐**的单转给另一个骑手。整批同上 |
| `POST` | `/api/config` | 批量改控制端开关 |
| `POST` | `/api/riders/{id}/online` | 强制某骑手上线 / 下线 |
| `POST` | `/api/riders/{id}/position` | 校准某骑手坐标（`{"lat":..,"lng":..}`）。**只改坐标，不动状态机** |

`dispatch` 与 `reassign` 刻意分成两个接口而非合并：两者前置条件正相反，失败原因
也不同（`ALREADY_CLAIMED` vs `WRONG_PHASE`），合成一个调用方就分不清自己错在哪。
详见 `api.rs:43–48` 的注释。

两条接口的**每一条**都单独过骑手容量校验（`scheduler.rs:215` / `:348`）：满员返回
`HELD_LIMIT_REACHED`，该条失败、后面继续，所以整批不会把任何人塞超上限。
强制派单（`assign_mode=forced`）同样受上限约束——`forced` 只决定骑手能否拒绝。
容量语义与生效上限的计算见 `docs/实现现状.md` §六「背单容量」。

`riders/{id}/position` 的坐标范围在 HTTP 层校验，业务层再兜底一次（HTTP 层可被绕过）。
另外它会把骑手的 `position_report_wall_ms` 刷成当前墙钟——派单范围要用这个时间戳
判断位置是否还有效（见下）。

#### `POST /api/config` 的两个新字段

| 字段 | 类型 | 范围 | 默认 | 说明 |
|---|---|---|---|---|
| `dispatch_radius_km` | number | 1 ~ 500 | 90 | 派单范围半径（km） |
| `recommend_percent` | number | 0 ~ 100 | 20 | 订单被标「推荐」的概率（%），与接单率无关 |

**这两个字段越界会返回 400，不做静默夹取**（其余老字段仍走 clamp）。理由：它们直接改变
"骑手能看见什么"，把 0 悄悄改成 1、把 9999 改成 500，管理员会以为配置生效了。

派单范围判的是 **骑手有效当前定位 → 订单取货点** 的球面距离，`<=` 半径即通过。
"有效"= 经纬度合法 + 最近一次客户端上报在 5 分钟内（`sim::dispatch::POSITION_TTL_MS`）。
没有有效定位时该骑手的大厅**为空**，不退化成"不限范围"。

### AI

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/api/ai` | 改 AI 开关 / 托管模式 |
| `POST` | `/api/ai/config` | 同上，等价路径 |
| `POST` | `/api/ai/reject` | 人工否决一条 AI 决策 |

### 骑手账号

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/accounts` | 列账号名单（含手机可达地址） |
| `POST` | `/api/accounts` | 建号 |
| `POST` | `/api/accounts/{name}/password` | 改 / 重置密码。`password` 缺省时服务端生成一个并回显 |
| `DELETE` | `/api/accounts/{name}` | 删账号 |

**建号响应里带明文密码和二维码**——这是全系统唯一一次能看到明文的窗口，
库里只存 Argon2 哈希（`api.rs:63–67`，实现见 `server/src/net/join.rs`）。

### 接入地址

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/api/join` | 换「手机该连哪儿」（`{"addr":"https://…"}`；`null` 或空串 = 恢复环境变量或自动探测） |

**只在本次运行内有效，不落库**：Cloudflared 每次给的域名不同，存库只会让下次
启动拿着一个已失效的地址生成二维码（`api.rs:72–77`）。

### 平台活动

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/activities` | 列全部活动（含已下架） |
| `POST` | `/api/activities` | 新建活动 |
| `POST` | `/api/activities/{id}/active` | 上架 / 下架（`{"active": false}`） |
| `DELETE` | `/api/activities/{id}` | 删除活动 |

`reward_cents` 单位是**分**（控制台按元填表，转换后再发）。
`target_orders` 必须 > 0，否则"跑 0 单给钱"会立刻给所有在线骑手发钱。

### 首页通知

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/notice` | 读通知 |
| `POST` | `/api/notice` | 写通知（覆盖） |
| `DELETE` | `/api/notice` | 清空 |

全局只有一条通知，改了就覆盖，没有历史版本（设计取舍见 `server/src/sim/notice.rs`）。

---

## 四、环境变量

启动配置全部走环境变量，无配置文件（`server/src/main.rs:10–19`）：

| 变量 | 默认 | 作用 |
|---|---|---|
| `RIDER_SIM_ADDR` | `127.0.0.1:8080` | 监听地址 |
| `RIDER_SIM_DB` | `rider_sim.db` | SQLite 路径；打不开自动降级内存库 |
| `RIDER_SIM_DATA` | 自动查找 `data/` | 剧本目录 |
| `RIDER_SIM_SEED` | 内置 | 随机种子 |
| `RIDER_SIM_ALLOW_CONTROL` | `false` | 无 token 时能否拿控制权（WS 与 HTTP 共用） |
| `RIDER_SIM_CONTROL_TOKEN` | 无 | 控制端令牌 |
| `RIDER_SIM_LLM` | `false` | 是否启用 LLM（无 Key 时自动关闭） |
| `RIDER_SIM_MAX_CONNECTIONS` | `64` | 同时在线上限 |
| `RIDER_SIM_PUBLIC_ADDR` | 自动探测 | 烽火台告知骑手「连哪个地址」用的主机 |
| `RIDER_SIM_PUBLIC_URL` | 无 | 手机该连的**完整**地址；配了就以它为准，二维码与客户端原样使用 |
| `RUST_LOG` | `info` | 日志级别 |

---

## 五、WS 消息总览

帧格式与字段不在本文维护。权威位置：

| 内容 | 位置 |
|---|---|
| 契约文字记录 | `packages/protocol.json`（`protocol_version: 1.0`） |
| 服务端实现 | `server/src/net/protocol.rs`（`ClientMessage` 枚举，41 行起） |
| 骑手端类型 | `client/lib/protocol.dart` |
| 控制台类型 | `server/console/src/protocol.ts` |
| 角色 | `rider` / `control` / `spectator`，按角色过滤下发 |
| 登录二维码 | `ridersim://login?host=&port=&name=&password=`，权威实现 `server/src/net/join.rs`，客户端解析 `client/lib/login_link.dart` |

`ClientMessage` 共 38 个变体、`SimEvent` 共 24 个变体；`packages/protocol.json` 只
分别记录了 26 与 18 个，差额清单见 `docs/实现现状.md` §四。

`report_incident`（仅 `rider`，2026-11-04 新增）是订单报备的唯一入口，目前只有
`kind = "merchant_slow"`：只在店里等餐（`Phase::WaitingFood`）时可报，重复报备幂等。
**报备不当场加时**——服务端只在订单上挂 `slow_reported_at_min`，出餐那一刻
（`tick::finish_waiting`）按「实际等餐分钟 × `config.report_slow_multiplier`」补承诺时限，
并广播 `order_extended`。倍率在控制台「平台设置 → 报备」调，合法区间 1.0~5.0。

`set_realtime` 的语义（2026-11-04 改）：实时档下**钟面直接等于控制端本机墙钟**。
控制台随 `tz_offset_min`（分钟，东为正，UTC+8 = 480）一起送，服务端据此把
`SystemTime` 的 UTC 分钟数换算成本地时间，并**每秒对表一次**；高峰计价、出餐、
时段判定用的都是这个钟面。没有 `tz_offset_min` 时退回 `wall_minute`，再缺用 UTC 兜底。
控制台在 `welcome` 时若发现已是实时档，会主动补发一次对表（幂等，只纠钟面）。

`stop_server`（仅 `control`）是 2026-11-04 新增的：控制台「基础设置 → 停止服务器」用它
停掉进程。收尾路径与 Ctrl-C 完全一致（停止监听 → 主循环 `final_flush` 落库 → 退出），
回执先于停机发出，所以控制台能先看到 ack 再看到断线。

---

## 六、外部工具

`.codebuddy/skills/rider-dispatch/` 提供了一套供外部工具（如 workbuddy）通过 HTTP
驱动派单的 skill 与 `references/api.md` + `scripts/dispatch.py`。该目录随仓库分发，
但定位是**代理技能缓存**，不是本项目对外承诺的稳定接口。
