//! 服务端主循环。**唯一持有 `&mut World` 的地方。**
//!
//! ## 单线程串行 = 抢单原子性
//!
//! 整个模拟跑在一个 tokio 任务里，`World` 就放在栈上。所有会改状态的入口
//! ——tick、抢单、切档、强制指派——都从这个任务里经过，天然互斥。
//! 这就是「10 个客户端抢 1 单，成功者恰好 1 个」不需要任何锁的原因。
//!
//! ```text
//!          ┌──────────── on_tick（每 tick_interval_ms 一次）────────────┐
//!          │  sim::tick(&mut world) → Vec<SimEvent> → hub.broadcast() │
//!          └─────────────────────────────────────────────────────────┘
//! socket ──▶ Inbound ──▶ on_inbound ──▶ scheduler::*(&mut world) ──▶ 事件
//! ```
//!
//! ## 两条「不许把循环卡住」的规矩
//!
//! 1. **绝不 `await` 网络。** LLM 计划走「本 tick 占坑、下 tick 收结果」
//!    的两段式（[`crate::llm::TacticalBrain::prepare`] / `finish`）；
//!    3 秒超时发生在后台任务里，tick 照常走。
//! 2. **任务裁决同理。** 骑手说一句话，服务端立刻回一句「已收到」，
//!    真正的判定结果稍后由 `ruling` 通道送回。

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    watch,
};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until};

use crate::human::{self, HostMode};
use crate::llm::{
    AiLayer, AiOrchestrator, BrainRequest, DirectorBrain, LayerKey, LayerModels, LlmClient,
    LlmConfig, ModelInfo, Opportunity, OpportunityReason, OpportunityVerdict, PlanFetch,
    PreparedPlan, PreparedWorldPlan, RulingSource, TacticalBrain, TaskJudge, TaskRuling,
    ValidatedWorldOp, WorldFetch, WorldRequest,
    customer::{ChatReply, CustomerBrain, ReplySource},
    stable_fingerprint,
};
use crate::net::protocol::IncidentKind;
use crate::net::{
    Ack, ApiAuth, ApiError, ClientMessage, ConnId, DispatchItem, Envelope, Hub, Inbound,
    PROTOCOL_VERSION, Role, RpcReply, RpcRequest, code, render_snapshot, server_info,
};
use crate::sim::{
    OrderId, RiderId,
    ai::LlmPlan,
    economy,
    event::{AiOpBrief, DecisionSource, SimEvent},
    geo::{LatLng, from_coord_system},
    rider::RiderKind,
    rider_key,
    scheduler::{self, ClaimError},
    station::{Station, StationKpi},
    tick::{self, TickInput},
    world::{CustomOrderSpec, World},
};
use crate::store::{ChatRecord, Store};

/// 实时档的秒级节拍：主循环每 1 秒醒一次。
const REALTIME_BEAT_MS: u64 = 1000;
/// 一个模拟分钟有多少真实毫秒。
const SIM_MINUTE_MS: u64 = 60_000;
const REQUEST_DEADLINE_GRACE: Duration = Duration::from_millis(500);

/// 服务端运行时选项。**与 `SimConfig` 分开**：这些是「服务器怎么跑」，
/// 不是「模拟世界怎么算」。
#[derive(Debug, Clone)]
pub struct AppOptions {
    /// 没带 token 的连接能不能拿控制权。
    ///
    /// **默认 `false`**：生产环境里控制端必须带 token，否则任何一个连上来
    /// 的客户端都能暂停全世界。开发时才显式打开。
    pub allow_control: bool,
    /// 控制端令牌。`hello.token = "control:<令牌>"` 与之相等才给控制权；
    /// `None` = 不接受令牌方式。
    pub control_token: Option<String>,
    /// 同时在线连接上限。
    pub max_connections: usize,
    /// 是否启用 LLM（没有 Key 时自动降级为关闭）。
    pub llm_enabled: bool,
    /// 每多少模拟分钟把进度写一次 `meta` 表。
    pub autosave_every_min: u64,
    /// 每多少 tick 给控制端推一次服务器状态。
    pub server_info_every_ticks: u64,
    /// 烽火台告诉骑手「连哪个地址」时该用哪个（`主机` 或 `主机:端口`）。
    ///
    /// 缺省时按 [`crate::net::join::reachable_hosts`] 的规则自己推：显式配置 >
    /// 监听地址 > 探测到的局域网 IP > 回环兜底。
    ///
    /// **开着代理 / VPN 的机器必须显式配它**：那种环境下默认路由指向虚拟网卡，
    /// 探测出来的是 fake-ip 段，骑手照着连必然超时。
    pub public_addr: Option<String>,
    /// 手机该连的**完整** WebSocket 地址（`wss://game.example.com/ws`）。
    ///
    /// 与 [`AppOptions::public_addr`] 的分工：`public_addr` 只换主机、端口与
    /// `/ws` 仍由服务端补；这个连协议、端口、路径都照用——反代在 https 后面
    /// （wss）、或把服务挂在子路径下时，只有完整地址能表达。
    ///
    /// 两个都配时**以它为准**（更具体的配置赢）。
    pub public_url: Option<String>,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            allow_control: false,
            control_token: None,
            max_connections: 64,
            llm_enabled: false,
            autosave_every_min: 60,
            server_info_every_ticks: 60,
            public_addr: None,
            public_url: None,
        }
    }
}

/// 后台任务送回来的一条任务裁决。
#[derive(Debug, Clone)]
struct PendingRuling {
    request_id: Option<u64>,
    rider_id: RiderId,
    order_id: OrderId,
    step: usize,
    task_id: String,
    rider_text: String,
    ruling: TaskRuling,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct TaskStepKey {
    order_id: OrderId,
    task_id: String,
    step: usize,
}

#[derive(Debug)]
enum InflightFallback {
    Customer {
        rider_id: RiderId,
        order_id: OrderId,
        reply: ChatReply,
    },
    Task(PendingRuling),
}

#[derive(Debug)]
struct InflightRequest {
    request_id: u64,
    layer: AiLayer,
    deadline: Instant,
    abort: AbortHandle,
    fallback: Option<InflightFallback>,
    task_key: Option<TaskStepKey>,
    /// 机会 → 请求 → 决策的稳定关联；事件型请求没有决策链。
    decision: Option<DecisionLink>,
}

/// 一次已成功启动的决策请求身份。三个 id 都不复用。
#[derive(Debug, Clone, Copy)]
struct DecisionLink {
    request_id: u64,
    decision_id: u64,
    opportunity_id: u64,
}

/// 已校验、等待下一个本地 tick 真正执行的决策。
#[derive(Debug, Clone, Copy)]
struct PendingExecution {
    link: DecisionLink,
    layer: &'static str,
    /// 响应阶段已经真实落地的策略 / 站长指令条数。
    already_applied: u64,
}

/// 一个等着开口的顾客。
///
/// 由 `on_tick` 从 [`SimEvent::ChatOpen`] 收下来，攒进队列。**不在收到的那一刻
/// 就发请求**：LLM 占坑是全局串行的（见 [`AiOrchestrator`]），有别的层在飞时
/// 得让路，所以先排队、下一 tick 再试。
#[derive(Debug)]
struct PendingChat {
    rider_id: RiderId,
    order_id: OrderId,
    /// 画像一行摘要，直接进提示词。
    context: String,
    /// LLM 不可用时的兜底开场白（零延迟、可复现）。
    fallback: String,
    /// 排队的绝对模拟分钟。排队期间订单可能已送达 / 改派，超时的话术就过期了。
    created_min: u64,
}

/// 顾客开口排队的有效期（模拟分钟）。超时的一律用兜底话术落地，
/// 不拿过期语境去问模型。
const CHAT_QUEUE_TTL_MIN: u64 = 30;

/// 后台送回来的一次顾客回应。
#[derive(Debug)]
struct ChatInbound {
    request_id: u64,
    rider_id: RiderId,
    order_id: OrderId,
    reply: ChatReply,
}

/// 后台「列出模型」的结果。
///
/// 带上 `conn_id` 是因为这是**点名要的**：谁点的回给谁，
/// 不像世界状态那样广播给所有控制端。
#[derive(Debug)]
struct ModelListing {
    conn_id: ConnId,
    outcome: Result<Vec<ModelInfo>, String>,
}

/// 后台任务送回来的一轮 AI 结果。
///
/// 三层**共用同一条通道**：编排器保证同一时刻只有一个在飞请求，
/// 所以回来的必定是当时占坑的那一层。
#[derive(Debug)]
enum AiInbound {
    /// 第二个 id 是用户可见的决策 id，与异步请求身份分开。
    Rider {
        request_id: u64,
        decision_id: u64,
        opportunity_id: Option<u64>,
        prepared: PreparedPlan,
        fetched: PlanFetch,
    },
    Director {
        request_id: u64,
        decision_id: u64,
        opportunity_id: Option<u64>,
        prepared: PreparedWorldPlan,
        fetched: WorldFetch,
    },
}

/// 主循环。
pub struct App {
    pub world: World,
    pub hub: Hub,
    pub store: Store,
    pub opts: AppOptions,
    /// 实际绑定的监听地址，[`App::serve`] 回填。
    ///
    /// 烽火台要拿它拼「手机的扫码地址」，所以不能在 `new` 里写死——
    /// 端口 0 只有在 `bind` 之后才知道最后落到哪儿。
    bound: Option<SocketAddr>,
    /// 烽火台里临时改的「手机该连哪儿」。**不落库**（2026-10-17 拍板）：
    /// 换了 Cloudflared 域名当场试一把，服务端一重启就回到环境变量 / 自动探测。
    ///
    /// 优先级最高——比 `RIDER_SIM_PUBLIC_URL` 还高，否则改完不生效等于没做这个入口。
    join_addr: Option<String>,

    brain: TacticalBrain,
    judge: TaskJudge,
    /// 烽火台大脑（世界导演）。只碰世界参数，不碰具体的人和单。
    director: DirectorBrain,
    /// **AI 顾客**：末端交付沟通里「说什么、要不要索赔」。
    ///
    /// 与三层共用同一个 [`AiOrchestrator`]，所以它花的额度就是派单决策的额度。
    customer: CustomerBrain,
    /// 三层 LLM 的统一出口。**由它决定「这一 tick 轮到哪一层」。**
    orchestrator: AiOrchestrator,
    /// LLM 接入配置（Key / Base URL / 模型）。控制台可改，落库后重启仍生效。
    ///
    /// **绝不下发**：任何给客户端的地方都只报「配没配」，不报内容。
    llm_config: LlmConfig,
    /// 分层模型（成本优化）。全空 = 三层共用全局模型。
    layer_models: LayerModels,

    inbound_tx: UnboundedSender<Inbound>,
    inbound_rx: Option<UnboundedReceiver<Inbound>>,
    ruling_tx: UnboundedSender<PendingRuling>,
    ruling_rx: Option<UnboundedReceiver<PendingRuling>>,
    plan_tx: UnboundedSender<AiInbound>,
    plan_rx: Option<UnboundedReceiver<AiInbound>>,
    /// 「列出模型」的后台结果回传口（网络慢，不能在主循环里等）。
    models_tx: UnboundedSender<ModelListing>,
    models_rx: Option<UnboundedReceiver<ModelListing>>,
    /// 顾客回应的后台回传口（同上：绝不把循环卡在 HTTP 上）。
    chat_tx: UnboundedSender<ChatInbound>,
    chat_rx: Option<UnboundedReceiver<ChatInbound>>,
    /// 攒着等开口的顾客。**有上限**：堆太多说明额度长期不够，
    /// 与其无限增长，不如把最老的丢掉——反正它那份兜底话术也过期了。
    pending_chats: VecDeque<PendingChat>,

    /// 唯一的在途请求。request_id 管异步生命周期，不复用决策 id。
    inflight: Option<InflightRequest>,
    next_request_id: u64,
    /// 同一任务步骤至多存在一个待完成裁决。
    pending_task_steps: HashSet<TaskStepKey>,
    /// 已经拿到、等下一个 tick 消费的计划。
    pending_plan: Option<LlmPlan>,
    /// 已经校验、等下一 tick 落地的世界操作（烽火台）。
    pending_world_ops: Vec<ValidatedWorldOp>,
    /// 烽火台自己的操作史，写进下一轮 prompt（「别反复横跳」）。
    world_history: Vec<String>,
    /// 最近一次世界操作（天气覆盖 / 佣金调整）的绝对模拟分钟。
    ///
    /// 给「世界长期缺少变化」这个决策机会用。只在内存、不落库——重启后从 0 算
    /// 起，等价于「新世界刚开始观察」，不会误判成停滞。
    last_world_op_min: u64,
    /// 真人在线时允许 AI 代管的模式（见 `human::host`）。
    host_mode: HostMode,
    /// 下一个 AI 决策 id（人工否决用它点名）。
    next_decision_id: u64,
    /// 已产出、**尚未落地**、因此还能被人工否决的那一条决策：`(id, layer)`。
    pending_decision: Option<(u64, &'static str)>,
    /// 人工否决记录（新的在前）。控制台展示，也留给后续决策参考。
    reject_log: Vec<serde_json::Value>,
    /// 决策追踪：从触发到落地的一条条记录（新的在前，有界）。
    ///
    /// 不存完整 prompt / 响应（体积与隐私），只存能回答「为什么调、模型说了什么、
    /// 平台做了什么、结果如何」的摘要。给控制台与长期评估用。
    decision_log: Vec<serde_json::Value>,
    /// 已发出请求的机会，按 decision_id 精确关联（不是全局单槽）。
    ///
    /// 异步结果回来时凭 decision_id 取回，杜绝「上一次机会串到下一次决策」。
    /// 请求没发出去（prepare / begin 失败）的机会不进这里，而是当场 abandon。
    decision_opportunities: HashMap<u64, Opportunity>,
    /// 已校验但尚未经过本地 tick 执行的决定；用来区分「建议通过」与「真的执行」。
    pending_execution: Option<PendingExecution>,
    /// 暂停前的倍率，恢复时用。
    paused_multiplier: u32,
    /// 节拍需要重排。切档 / 对齐时钟后置位，让主循环从现在重新计时。
    ///
    /// 不重排会出两种洋相：实时档刚对齐完，被上一档剩下的节拍立刻推走一分钟；
    /// 从实时档切回 8x，要干等 60 秒才走下一格。
    beat_reset: bool,
    /// 最近一次大脑结论（给控制端看）。
    last_brain_note: String,
    tick_count: u64,
    /// 控制端闭包里产生的待广播事件。
    ///
    /// 闭包拿到的是 `&mut App`，没法同时调用 `self.publish(&mut self)`，
    /// 所以先攒在这里，出闭包后统一广播。
    outbox: Vec<SimEvent>,
    /// 控制端指令的业务失败。
    outbox_err: Option<ClaimError>,

    /// 「停止服务器」的出口，[`App::serve`] 起 HTTP 之前塞进来。
    ///
    /// `None` = 没起服务（测试里直接跑 `run`），此时 `stop_server` 只回执不生效——
    /// 没有监听端口就没有可停的东西。
    ///
    /// 为什么不是 `std::process::exit`：停服务要**先落库再退出**，`run` 末尾的
    /// `final_flush()` 才是收尾。硬切会把最后一档进度丢在内存里。
    stop_tx: Option<watch::Sender<bool>>,

    /// 控制端所在时区相对 UTC 的偏移（分钟，东为正；UTC+8 = 480）。
    ///
    /// 实时档靠它把「本机墙钟」换算成模拟时钟的分钟数：服务端自己的时区未必
    /// 与操作者一致（容器里通常是 UTC），**时钟要跟着操作者走**，否则晚上八点
    /// 进游戏会被判成凌晨，高峰计价与出餐系数全错。
    ///
    /// `None` = 还没有控制端报过时区，实时档退回「对齐一次就不再纠正」的老路子。
    clock_offset_min: Option<i32>,
}

impl App {
    /// 组装主循环。**不建数据库连接**——那个交给调用方，方便换成内存库。
    pub fn new(world: World, store: Store, opts: AppOptions) -> Self {
        let (inbound_tx, inbound_rx) = unbounded_channel();
        let (ruling_tx, ruling_rx) = unbounded_channel();
        let (plan_tx, plan_rx) = unbounded_channel();
        let (models_tx, models_rx) = unbounded_channel();
        let (chat_tx, chat_rx) = unbounded_channel();

        // LLM 接入的优先级：控制台存下来的 > 环境变量 > 空配置。
        //
        // 命令行没开 LLM（`RIDER_SIM_LLM` 缺省 false）时**不读环境变量**，
        // 避免「明明没开却在烧配额」；但控制台显式填过 Key 就认——
        // 那是人的明确意图，且要能在重启后恢复。
        let env_llm = opts.llm_enabled;
        let llm_config = load_llm_config(&store).unwrap_or_else(|| {
            if env_llm {
                LlmConfig::from_env()
            } else {
                LlmConfig::default()
            }
        });
        // 分层模型：骑手层高频要便宜，烽火台层低频可以贵一点。
        // 没配（默认）时三层都用全局模型，行为与从前逐字节一致。
        //
        // 控制台改过的分层模型落库，重启后优先于环境变量——否则在界面上
        // 选好的模型一重启就被 `RIDER_SIM_*` 覆盖回去，很难解释。
        let layer_models = load_layer_models(&store).unwrap_or_else(LayerModels::from_env);
        let (brain, judge, director, customer) = if llm_config.has_key() {
            (
                TacticalBrain::from_config(&llm_config.for_layer(&layer_models, LayerKey::Rider)),
                TaskJudge::from_config(&llm_config),
                DirectorBrain::from_config(
                    &llm_config.for_layer(&layer_models, LayerKey::Director),
                ),
                CustomerBrain::from_config(&llm_config),
            )
        } else {
            (
                TacticalBrain::disabled(),
                TaskJudge::disabled(),
                DirectorBrain::disabled(),
                CustomerBrain::disabled(),
            )
        };

        // 编排器：系统里唯一的 LLM 调用出口。没 Key 就是关闭状态。
        let mut orchestrator = AiOrchestrator::from_config(&llm_config);
        // Station 是共享决策闭环，不是独立 Agent：运力失衡进 Rider 请求上下文，
        // station_ops 与骑手动作共享校验与执行链。它没有独立机会/请求，
        // 所以编排器里的 Station 槽保持关闭，避免定时空转。
        orchestrator.set_layer_enabled(AiLayer::Station, false);

        let mut opts = opts;
        // 「允许调用 LLM」= 命令行开过，或控制台配过 Key。
        opts.llm_enabled = env_llm || llm_config.has_key();

        let mut world = world;
        // 「真的去调」仍由控制台的 LLM 开关决定：控制台配的 Key 不会一重启就烧配额，
        // 只有命令行显式开过才在启动时自动打开大脑。
        world.cfg.llm_brain_enabled = env_llm && brain.is_enabled();

        // 控制台存过的骑手名单，重启后接着用。
        if let Some(names) = load_rider_names(&store) {
            world.apply_rider_names(&names);
        }

        let paused_multiplier = if world.cfg.speed_multiplier == 0 {
            1
        } else {
            world.cfg.speed_multiplier
        };

        Self {
            world,
            hub: Hub::new(),
            store,
            opts,
            bound: None,
            join_addr: None,
            layer_models,
            brain,
            judge,
            director,
            customer,
            orchestrator,
            llm_config,
            inbound_tx,
            inbound_rx: Some(inbound_rx),
            ruling_tx,
            ruling_rx: Some(ruling_rx),
            plan_tx,
            plan_rx: Some(plan_rx),
            models_tx,
            models_rx: Some(models_rx),
            chat_tx,
            chat_rx: Some(chat_rx),
            pending_chats: VecDeque::new(),
            inflight: None,
            next_request_id: 1,
            pending_task_steps: HashSet::new(),
            pending_plan: None,
            pending_world_ops: Vec::new(),
            world_history: Vec::new(),
            last_world_op_min: 0,
            host_mode: HostMode::default(),
            next_decision_id: 1,
            pending_decision: None,
            reject_log: Vec::new(),
            decision_log: Vec::new(),
            decision_opportunities: HashMap::new(),
            pending_execution: None,
            paused_multiplier,
            beat_reset: false,
            last_brain_note: String::new(),
            tick_count: 0,
            outbox: Vec::new(),
            outbox_err: None,
            stop_tx: None,
            clock_offset_min: None,
        }
    }

    /// 给 HTTP 路由用的入口队列。
    pub fn inbound(&self) -> UnboundedSender<Inbound> {
        self.inbound_tx.clone()
    }

    pub fn llm_enabled(&self) -> bool {
        self.opts.llm_enabled && self.brain.is_enabled()
    }

    fn llm_allowed(&self) -> bool {
        self.llm_enabled() && self.world.cfg.llm_brain_enabled
    }

    fn allocate_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    fn register_request(
        &mut self,
        request_id: u64,
        layer: AiLayer,
        handle: &tokio::task::JoinHandle<()>,
        fallback: Option<InflightFallback>,
        task_key: Option<TaskStepKey>,
    ) -> bool {
        self.register_request_linked(request_id, layer, handle, fallback, task_key, None)
    }

    fn register_request_linked(
        &mut self,
        request_id: u64,
        layer: AiLayer,
        handle: &tokio::task::JoinHandle<()>,
        fallback: Option<InflightFallback>,
        task_key: Option<TaskStepKey>,
        decision: Option<DecisionLink>,
    ) -> bool {
        if self.inflight.is_some() || self.orchestrator.inflight() != Some(layer) {
            handle.abort();
            tracing::error!(
                request_id,
                layer = layer.key(),
                "LLM request registration violated the single-flight invariant"
            );
            self.orchestrator.record_stale(layer);
            self.orchestrator.record_cancel(layer);
            return false;
        }

        self.inflight = Some(InflightRequest {
            request_id,
            layer,
            deadline: Instant::now() + self.llm_config.effective_timeout() + REQUEST_DEADLINE_GRACE,
            abort: handle.abort_handle(),
            fallback,
            task_key,
            decision,
        });
        true
    }

    fn finish_request(&mut self, request_id: u64, layer: AiLayer) -> bool {
        let Some(active) = self.inflight.as_ref() else {
            self.orchestrator.record_stale(layer);
            tracing::warn!(
                request_id,
                layer = layer.key(),
                "discarded late LLM response"
            );
            return false;
        };
        if active.request_id != request_id || active.layer != layer {
            self.orchestrator.record_stale(layer);
            tracing::warn!(
                request_id,
                active_request_id = active.request_id,
                layer = layer.key(),
                active_layer = active.layer.key(),
                "discarded superseded LLM response"
            );
            return false;
        }
        if Instant::now() > active.deadline {
            self.expire_request(request_id);
            self.orchestrator.record_stale(layer);
            return false;
        }

        self.inflight = None;
        self.orchestrator.finish(layer);
        true
    }

    fn expire_request(&mut self, request_id: u64) {
        let Some(active) = self
            .inflight
            .take_if(|request| request.request_id == request_id)
        else {
            return;
        };
        active.abort.abort();
        self.orchestrator
            .record_failure_kind(active.layer, crate::llm::LlmFailureKind::Timeout);
        self.orchestrator.record_fallback(active.layer);
        // 超时也是一轮的结束：必须归还编排器的单飞槽。`record_failure_kind` 只记
        // 统计、`record_fallback` 只记回退，两者都不清 `orchestrator.inflight`。
        // 漏掉这一步的后果是：app.inflight 已清空，但 next_due 永远看见
        // orchestrator.inflight = Some，之后所有层的 LLM 调用全部永久停摆。
        self.orchestrator.finish(active.layer);
        if active.layer == AiLayer::Rider {
            self.brain.release_request_slot();
        }
        if let Some(link) = active.decision {
            self.complete_decision_link(
                link,
                active.layer.key(),
                OpportunityVerdict::TimedOut,
                "request deadline expired",
            );
        }
        tracing::warn!(
            request_id,
            layer = active.layer.key(),
            "LLM request deadline expired; request aborted"
        );
        self.apply_request_fallback(active.fallback);
        if let Some(key) = active.task_key {
            self.pending_task_steps.remove(&key);
        }
    }

    fn cancel_request(&mut self, layer: Option<AiLayer>, reason: &'static str) {
        let should_cancel = self
            .inflight
            .as_ref()
            .is_some_and(|request| layer.is_none_or(|layer| request.layer == layer));
        if !should_cancel {
            return;
        }
        let Some(active) = self.inflight.take() else {
            return;
        };
        active.abort.abort();
        self.orchestrator.record_cancel(active.layer);
        if let Some(link) = active.decision {
            self.complete_decision_link(
                link,
                active.layer.key(),
                OpportunityVerdict::Cancelled,
                reason,
            );
        }
        tracing::info!(
            request_id = active.request_id,
            layer = active.layer.key(),
            reason,
            "LLM request cancelled"
        );
        self.apply_request_fallback(active.fallback);
        if let Some(key) = active.task_key {
            self.pending_task_steps.remove(&key);
        }
    }

    fn apply_request_fallback(&mut self, fallback: Option<InflightFallback>) {
        match fallback {
            Some(InflightFallback::Customer {
                rider_id,
                order_id,
                reply,
            }) => self.apply_customer_reply(rider_id, order_id, reply),
            Some(InflightFallback::Task(mut ruling)) => {
                ruling.request_id = None;
                ruling.ruling.source = RulingSource::Keyword;
                self.on_ruling(ruling);
            }
            None => {}
        }
    }

    fn cancel_pending_execution(&mut self, layer: &'static str, note: &str) {
        let pending = match self.pending_execution {
            Some(p) if p.layer == layer => {
                self.pending_execution = None;
                p
            }
            _ => return,
        };
        if let Some(rec) = self
            .decision_log
            .iter_mut()
            .find(|r| r["decision_id"] == pending.link.decision_id)
        {
            if let Some(obj) = rec.as_object_mut() {
                obj.insert("outcome".into(), json!(OpportunityVerdict::Cancelled.key()));
                obj.insert("note".into(), json!(note));
            }
        }
        if let Some(opp) = self
            .decision_opportunities
            .remove(&pending.link.decision_id)
        {
            self.orchestrator.finish_opportunity(
                opp.id,
                OpportunityVerdict::Cancelled,
                self.world.elapsed_min,
            );
        }
    }

    fn discard_pending_decision(&mut self, layer: &'static str) {
        self.cancel_pending_execution(layer, "pending decision discarded");
        match layer {
            "rider" => self.pending_plan = None,
            "director" => self.pending_world_ops.clear(),
            _ => return,
        }
        if self
            .pending_decision
            .is_some_and(|(_, pending_layer)| pending_layer == layer)
        {
            self.pending_decision = None;
        }
    }

    /// 当前一个 tick 的现实时长。
    pub fn period(&self) -> Duration {
        // 实时档：世界仍然一分钟一拍，但主循环改成 1 秒醒一次——
        // 只有累计满 60 秒才推进世界，中间那些拍子用来按真实秒
        // 推进「实时出餐」，30 秒的单不会等到下一个整分钟。
        if self.world.cfg.realtime {
            return Duration::from_millis(REALTIME_BEAT_MS);
        }
        Duration::from_millis(self.world.cfg.tick_interval_ms().max(1))
    }

    /// 当前真实墙钟毫秒。只用于「实时出餐」这类必须贴着现实时间的判定。
    fn wall_ms_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 控制端所在时区的「当日第几分钟」。没有时区信息时返回 `None`。
    fn wall_clock_minute(&self) -> Option<u32> {
        let off = self.clock_offset_min?;
        Some((utc_minute_of_day() as i64 + off as i64).rem_euclid(1440) as u32)
    }

    /// 把模拟钟面按本机墙钟纠正一次，返回新的分钟数。
    ///
    /// **只动 `sim_minute`（跨零点时连带 `day`）**：截止时间全挂在 `elapsed_min` 上，
    /// 改它会让在跑的单凭空超时或凭空续命——`World::align_clock` 的注释里写着同一条。
    ///
    /// 跨零点的判定用「前一刻已在午夜之后、此刻落在凌晨」这条窄带，而不是
    /// `target < prev`：时区改错、手动对齐都可能让 target 变小，那不是新的一天。
    fn apply_wall_clock(&mut self) -> Option<u32> {
        let target = self.wall_clock_minute()?;
        let prev = self.world.sim_minute;
        if target == prev {
            return Some(target);
        }
        if prev >= 23 * 60 + 30 && target < 60 {
            self.world.day += 1;
        }
        self.world.sim_minute = target;
        Some(target)
    }

    /// 实时档每秒的对表。暂停时不推钟——「暂停」的语义是世界冻住。
    fn sync_wall_clock(&mut self) {
        if self.world.cfg.speed_multiplier == 0 {
            return;
        }
        self.apply_wall_clock();
    }

    /// 绑定端口 + 跑主循环。Ctrl-C 或监听失败时退出。
    pub async fn serve(mut self, addr: SocketAddr) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let bound = listener.local_addr().unwrap_or(addr);
        self.bound = Some(bound);
        let join_hosts = crate::net::join::reachable_hosts(bound, self.configured_join_addr());
        tracing::info!(
            addr = %bound,
            ws = %format!("ws://{bound}{}", crate::net::WS_PATH),
            console = %format!("http://{bound}/"),
            api = %format!("http://{bound}{}", crate::net::api::STATE_PATH),
            seed = self.world.seed,
            db = %self.store.path().display(),
            llm = self.llm_enabled(),
            "骑手模拟器已启动"
        );
        match join_hosts.first() {
            Some(h) if bound.ip().is_loopback() => tracing::warn!(
                join = %h,
                "只监听了回环地址，手机连不上——要让骑手扫码进来，请设 RIDER_SIM_ADDR=0.0.0.0:8080"
            ),
            Some(h) => tracing::info!(join = %h, "骑手扫码地址（烽火台面板里也能看到）"),
            None => {}
        }

        let router = crate::net::router(
            self.inbound(),
            ApiAuth {
                token: self.opts.control_token.clone(),
                allow_control: self.opts.allow_control,
            },
        );
        let (tx, rx) = watch::channel(false);
        // 控制台「停止服务器」走这条**反向**通道：主循环收到指令后翻转它，
        // axum 于是走和 Ctrl-C 完全相同的优雅停机路径（不再接新连接 → 主循环收尾）。
        let (stop_tx, mut stop_rx) = watch::channel(false);
        self.stop_tx = Some(stop_tx);
        let app_task = tokio::spawn(self.run(rx));

        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => tracing::info!("收到中断信号，正在收尾"),
                _ = stop_rx.changed() => tracing::info!("控制台请求停止服务，正在收尾"),
            }
        });
        let result = server.await;
        let _ = tx.send(true);
        let _ = app_task.await;
        result
    }

    /// 主循环本体。
    ///
    /// `select!` 的几条腿：定时 tick、网络消息、任务裁决、LLM 计划、模型清单。
    /// 只有第一条会推进世界，其余几条都只是「改变输入」。
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> std::io::Result<()> {
        let mut inbound = self.inbound_rx.take().expect("run 只能调用一次");
        let mut rulings = self.ruling_rx.take().expect("run 只能调用一次");
        let mut plans = self.plan_rx.take().expect("run 只能调用一次");
        let mut models = self.models_rx.take().expect("run 只能调用一次");
        let mut chats = self.chat_rx.take().expect("run 只能调用一次");

        self.maybe_start_plan();
        let mut next = Instant::now() + self.period();
        // 实时档下每 1 秒醒一次，攒够 60 秒才真正走一个世界 tick。
        let mut realtime_acc_ms: u64 = 0;

        loop {
            let request_deadline = self
                .inflight
                .as_ref()
                .map(|request| (request.request_id, request.deadline));
            tokio::select! {
                _ = sleep_until(next) => {
                    if self.world.cfg.realtime {
                        // 每秒一次：先把真人等餐按真实墙钟推进（不碰模拟时钟）。
                        let mut events = Vec::new();
                        tick::pump_waiting(&mut self.world, Self::wall_ms_now(), &mut events);
                        if !events.is_empty() {
                            self.publish(&events);
                        }
                        // **每秒纠正一次钟面**，而不是靠「攒够 60 秒走一分钟」的累加器。
                        // 累加器会漂：一次卡顿、一次节拍重排，误差就留在那里再也回不来；
                        // 实时档的承诺是「钟表就是墙钟」，那就每秒重新对一次表。
                        self.sync_wall_clock();
                        realtime_acc_ms += REALTIME_BEAT_MS;
                        if realtime_acc_ms >= SIM_MINUTE_MS {
                            realtime_acc_ms -= SIM_MINUTE_MS;
                            self.on_tick();
                        }
                    } else {
                        self.on_tick();
                    }
                    next = Instant::now() + self.period();
                }
                _ = async {
                    if let Some((_, deadline)) = request_deadline {
                        sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if let Some((request_id, _)) = request_deadline {
                        self.expire_request(request_id);
                    }
                }
                Some(msg) = inbound.recv() => {
                    self.on_inbound(msg);
                    // 控速类指令会改节拍长度（16ms 到 60s 都可能），
                    // 处理完立刻重排下一次 tick，别让世界等旧的节拍。
                    if self.beat_reset {
                        self.beat_reset = false;
                        realtime_acc_ms = 0;
                        next = Instant::now() + self.period();
                    }
                }
                Some(r) = rulings.recv() => self.on_ruling(r),
                Some(ai) = plans.recv() => self.on_ai(ai),
                Some(m) = models.recv() => self.on_models(m),
                Some(c) = chats.recv() => self.on_chat_reply(c),
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }

        self.final_flush();
        Ok(())
    }

    // -----------------------------------------------------------------
    // tick
    // -----------------------------------------------------------------

    /// 切回模拟档时把真人请下线：加速世界里「秒级出餐」与「真实 100 米」
    /// 都失真。手上的单不动——人下线，单照常送完（与强制下线同一口径）。
    fn kick_humans_offline(&mut self) {
        let mut ids = Vec::new();
        for r in &mut self.world.riders {
            if r.kind == RiderKind::Human && r.online {
                r.online = false;
                ids.push(r.id);
            }
        }
        for rid in ids {
            if let Some(ev) = scheduler::state_event(&self.world, rid) {
                self.outbox.push(ev);
            }
        }
    }

    fn on_tick(&mut self) {
        // 暂停：倍率 0 时世界完全冻住，但网络照常收发（否则客户端会以为掉线）。
        if self.world.cfg.speed_multiplier == 0 {
            return;
        }

        // 烽火台上一轮拿到的世界操作，在这一 tick 前落地。
        let director_applied = self.apply_pending_world_ops();
        self.complete_pending_execution("director", director_applied);
        if matches!(self.pending_decision, Some((_, "director"))) {
            self.pending_decision = None; // 已落地，不能再撤
        }

        let pending_rider_decision = self
            .pending_execution
            .filter(|p| p.layer == "rider")
            .map(|p| p.link.decision_id);
        let plan = self.pending_plan.take();
        if plan.is_some() && matches!(self.pending_decision, Some((_, "rider"))) {
            self.pending_decision = None; // 已交给 tick，不能再撤
        }
        // 交出去的只是结论：谁是真人、该不该托管，都由 `human/` 判完再进来。
        let hosted_humans = self.hosted_humans();
        let events = tick::tick(
            &mut self.world,
            TickInput {
                llm_plan: plan,
                ai_off: self.host_mode == HostMode::Off,
                hosted_humans,
            },
        );
        self.tick_count += 1;

        // 骑手计划在这里才真正执行。事件里出现同一 decision_id 的 LLM 决策，
        // 才说明建议不是只「通过校验」而是真的改了世界。
        let rider_applied = pending_rider_decision
            .map(|decision_id| {
                events
                    .iter()
                    .filter(|ev| {
                        matches!(
                            ev,
                            SimEvent::AiDecision {
                                source: DecisionSource::Llm,
                                decision_id: id,
                                ..
                            } if *id == decision_id
                        )
                    })
                    .map(|ev| match ev {
                        SimEvent::AiDecision { assignments, .. } => assignments.len().max(1) as u64,
                        _ => 0,
                    })
                    .sum::<u64>()
            })
            .unwrap_or(0);
        self.complete_pending_execution("rider", rider_applied);

        // 顾客开口是**内部信号**：sim 层只负责掷骰子（可复现、零 token），
        // 「说什么」归 app 层。先收下来排队，等坑位空了再发请求——
        // **绝不在这里 await**，否则一次 HTTP 就把整个 tick 卡住了。
        for ev in &events {
            if let SimEvent::ChatOpen {
                order_id,
                rider_id,
                context,
                fallback,
            } = ev
            {
                // 同一 (骑手, 订单) 只排一个：ChatOpen 本就该一单一次，
                // 但重复事件（重放 / 改派）不能攒成两次付费对话。
                if self
                    .pending_chats
                    .iter()
                    .any(|p| p.rider_id == *rider_id && p.order_id == *order_id)
                {
                    continue;
                }
                // 队列有上限：堆太多说明额度长期不够，与其无限增长，
                // 不如丢掉最老的——它那份兜底开场白的时点早就过去了。
                if self.pending_chats.len() >= 32 {
                    self.pending_chats.pop_front();
                }
                self.pending_chats.push_back(PendingChat {
                    rider_id: *rider_id,
                    order_id: *order_id,
                    context: context.clone(),
                    fallback: fallback.clone(),
                    created_min: self.world.elapsed_min,
                });
            }
        }

        self.publish(&events);

        if self.opts.server_info_every_ticks > 0
            && self
                .tick_count
                .is_multiple_of(self.opts.server_info_every_ticks)
        {
            self.push_server_info();
        }
        self.maybe_start_plan();
        // 派单决策优先占坑；它没占上（或已经飞完）时，顾客才有机会开口。
        // 同一时刻只有一个在飞，所以对话确实会挤掉派单——这是当初的取舍。
        self.maybe_start_chat();
    }

    /// 广播事件，并顺手处理需要落库的部分。
    fn publish(&mut self, events: &[SimEvent]) {
        for ev in events {
            // `ChatOpen` 是内部信号，`on_tick` 已经把它落成一条 `ChatMessage` 了；
            // 这里再发一遍，客户端会收到一条没有内容的空消息。
            if matches!(ev, SimEvent::ChatOpen { .. }) {
                continue;
            }
            if let SimEvent::DayClosed { day, ledgers, .. } = ev {
                match self.store.save_day(*day, ledgers) {
                    Ok(r) => tracing::info!(day, ledgers = r.ledgers, "日结已落库"),
                    Err(e) => {
                        tracing::warn!(error = %e, "日结落库失败，本局数据只留在内存")
                    }
                }
            }
            // 会话落库：**包括骑手自己说的那条**。落库失败只是丢一条聊天记录，
            // 绝不能连累广播——玩家该看到的消息还得照发。
            if let SimEvent::ChatMessage {
                order_id,
                from,
                text,
                kind,
                day,
                sim_minute,
                compensation_cents,
                fault,
            } = ev
                && let Err(e) = self.store.save_chat(&ChatRecord {
                    order_id: *order_id,
                    day: *day,
                    sim_minute: *sim_minute,
                    sender: *from,
                    kind: *kind,
                    text: text.as_str(),
                    compensation_cents: *compensation_cents,
                    fault: *fault,
                })
            {
                tracing::warn!(error = %e, order = order_id, "会话消息落库失败");
            }
            self.hub.broadcast(&self.world, ev);
        }

        let every = self.opts.autosave_every_min.max(1);
        if self.world.elapsed_min > 0 && self.world.elapsed_min.is_multiple_of(every) {
            let _ =
                self.store
                    .save_progress(self.world.seed, self.world.day, self.world.elapsed_min);
        }
    }

    /// 三层 AI 的完整状态。控制台 AI Tab（`server_info.ai`）与
    /// `GET /api/ai` 共用这一份口径，避免两边各说各话。
    ///
    /// **不含任何 Key**，只报「配没配」。
    fn ai_state(&self) -> serde_json::Value {
        let station = Station::for_world(&self.world);
        let kpi = StationKpi::compute(&self.world, &station);
        let bs = self.brain.stats();
        let task_stats = self.orchestrator.task_judge_stats();
        let cache_total = bs.cached_hits + bs.calls;
        let hit_rate = if cache_total == 0 {
            0.0
        } else {
            bs.cached_hits as f64 / cache_total as f64
        };
        json!({
            "llm_configured": self.llm_config.has_key(),
            "llm_model": self.llm_config.model,
            "llm_base_url": self.llm_config.base_url,
            "brain_enabled": self.world.cfg.llm_brain_enabled,
            "host_mode": self.host_mode.key(),
            // 成本优化：三层各用什么模型 + 指纹缓存命中率。
            "models": LayerKey::ALL.iter().map(|&l| {
                (l.key().to_string(), json!(self.llm_config.model_for(&self.layer_models, l)))
            }).collect::<serde_json::Map<_, _>>(),
            "cache": {
                "hits": bs.cached_hits,
                "calls": bs.calls,
                "hit_rate": hit_rate,
            },
            "budget": {
                "calls_today": self.orchestrator.calls_today(self.world.day),
                "max_calls_per_day": self.orchestrator.max_calls_per_day(),
                "inflight": self.orchestrator.inflight().map(|l| l.key()),
            },
            "layers": AiLayer::ALL.iter().map(|&l| {
                let s = self.orchestrator.stats(l);
                json!({
                    "layer": l.key(),
                    "enabled": self.orchestrator.layer_enabled(l),
                    "interval_min": l.min_interval_min(),
                    "calls": s.calls,
                    "failures": s.failures,
                    "applied": s.applied,
                    "dropped": s.dropped,
                    "fallbacks": s.fallbacks,
                    "timeouts": s.timeouts,
                    "rate_limited": s.rate_limited,
                    "provider_errors": s.provider_errors,
                    "invalid_json": s.invalid_json,
                    "invalid_output": s.invalid_output,
                    "no_action": s.no_action,
                    "cancelled": s.cancelled,
                    "stale_results": s.stale_results,
                })
            }).collect::<Vec<_>>(),
            "task_judge": {
                "calls": task_stats.calls,
                "failures": task_stats.failures,
                "fallbacks": task_stats.fallbacks,
                "timeouts": task_stats.timeouts,
                "rate_limited": task_stats.rate_limited,
                "provider_errors": task_stats.provider_errors,
                "invalid_json": task_stats.invalid_json,
                "invalid_output": task_stats.invalid_output,
                "cancelled": task_stats.cancelled,
                "stale_results": task_stats.stale_results,
            },
            "station": {
                "id": station.id,
                "name": station.name,
                "rider_count": station.rider_ids.len(),
                "kpi": kpi,
            },
            // 还能撤的那一条决策（控制台据此亮「否决」按钮）。
            "rejectable": self.pending_decision.map(|(id, layer)| json!({
                "decision_id": id,
                "layer": layer,
            })),
            "reject_log": self.reject_log,
            // 问题驱动：当前机会板 + 决策追踪闭环（摘要，不含 prompt / Key）。
            "opportunities": self.orchestrator.opportunities(),
            "opportunity_gate": self.orchestrator.opportunity_gate(),
            "decisions": self.decision_log,
            "request": self.inflight.as_ref().map(|r| json!({
                "layer": r.layer.key(),
                "request_id": r.request_id,
                "decision_id": r.decision.map(|d| d.decision_id),
                "opportunity_id": r.decision.map(|d| d.opportunity_id).filter(|id| *id != 0),
                "deadline_secs": r.deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f32(),
            })),
            "last_error": {
                "rider": self.brain.last_error(),
                "director": self.director.last_error(),
            },
            "customer": {
                "calls": self.orchestrator.customer_stats().calls,
                "failures": self.orchestrator.customer_stats().failures,
                "timeouts": self.orchestrator.customer_stats().timeouts,
            },
        })
    }

    /// `POST /api/ai`：改开关与托管模式。**只改给出的字段**。
    fn rpc_set_ai(&mut self, patch: &crate::net::AiPatch) -> RpcReply {
        if let Some(on) = patch.enabled {
            self.world.cfg.llm_brain_enabled = on;
            if !on {
                self.cancel_request(None, "llm_disabled");
                self.discard_pending_decision("rider");
                self.discard_pending_decision("director");
            }
        }
        for (layer, flag) in [
            (AiLayer::Rider, patch.rider),
            (AiLayer::Station, patch.station),
            (AiLayer::Director, patch.director),
        ] {
            if let Some(on) = flag {
                // Station 没有独立请求：打开开关只表示允许共享决策携带 station_ops，
                // 不会触发一次单独 LLM 调用，也不会饿死骑手层。
                self.orchestrator.set_layer_enabled(layer, on);
                if !on {
                    match layer {
                        AiLayer::Rider => {
                            self.cancel_request(Some(layer), "rider_layer_disabled");
                            self.discard_pending_decision("rider");
                        }
                        AiLayer::Director => {
                            self.cancel_request(Some(layer), "director_layer_disabled");
                            self.discard_pending_decision("director");
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(mode) = patch.host_mode.as_deref() {
            let Some(m) = HostMode::from_key(mode) else {
                return Err(ApiError::bad_request(format!(
                    "未知托管模式：{mode}（可选 simulated_only / autopilot / off）"
                )));
            };
            self.host_mode = m;
        }
        Ok(self.ai_state())
    }

    /// `POST /api/ai/reject`：人工否决。
    ///
    /// 只有**还没落地**的决策撤得掉（骑手层的待指派、烽火台的待生效世界操作）。
    /// 已经生效的（策略、已经派出去的单）撤不回来，但会记进否决台账——
    /// 控制台看得见「人否决了什么」，后续 AI 也会读到这份记录。
    fn rpc_reject_ai(&mut self, decision_id: u64) -> RpcReply {
        let layer = match self.pending_decision {
            Some((id, layer)) if id == decision_id => {
                match layer {
                    "rider" => {
                        self.pending_plan = None;
                    }
                    "director" => {
                        self.pending_world_ops.clear();
                    }
                    _ => {}
                }
                self.pending_decision = None;
                self.cancel_pending_execution(layer, "rejected by control");
                self.reject_log.insert(
                    0,
                    json!({ "decision_id": decision_id, "layer": layer, "result": "reverted" }),
                );
                Some(layer)
            }
            _ => {
                self.reject_log.insert(
                    0,
                    json!({ "decision_id": decision_id, "layer": "unknown", "result": "already_applied" }),
                );
                None
            }
        };
        // 台账只留最近 20 条。
        self.reject_log.truncate(20);
        // 同步把追踪记录里那条决策标成 rejected——否决是决策的最终结局，
        // 不能只躺在台账里、追踪视图却还显示 applied。
        if let Some(rec) = self
            .decision_log
            .iter_mut()
            .find(|r| r["decision_id"] == decision_id)
            && layer.is_some()
        {
            if let Some(obj) = rec.as_object_mut() {
                obj.insert("outcome".into(), json!("rejected"));
            }
        }

        Ok(json!({
            "ok": layer.is_some(),
            "rejected": layer.is_some(),
            "decision_id": decision_id,
            "layer": layer,
            "reason": if layer.is_some() { "已撤销，未落地" } else { "该决策已生效或不存在，仅记入台账" },
        }))
    }

    /// 给控制端推一份服务器状态（不含任何 Key）。
    fn push_server_info(&mut self) {
        let mut info = server_info(&self.world, &self.hub.stats(), self.llm_enabled(), false);
        if let Some(obj) = info.as_object_mut() {
            obj.insert("brain_note".into(), json!(self.last_brain_note));
            obj.insert("brain_calls_today".into(), json!(self.brain.calls_today()));
            obj.insert(
                "brain_max_calls_per_day".into(),
                json!(self.brain.max_calls_per_day()),
            );
            // 三层 AI 的统一口径：开关、预算、各层统计、站点 KPI、否决记录。
            obj.insert("ai".into(), self.ai_state());
            // 只发给控制端（send_to_control），所以可以回模型信息；
            // **Key 永远不出现在这里**，只报「配没配」。
            obj.insert("llm_configured".into(), json!(self.llm_config.has_key()));
            obj.insert("llm_base_url".into(), json!(self.llm_config.base_url));
            obj.insert("llm_model".into(), json!(self.llm_config.model));
        }
        self.hub
            .send_to_control(&Envelope::new("server_info", info));
    }

    fn final_flush(&mut self) {
        let _ = self
            .store
            .save_progress(self.world.seed, self.world.day, self.world.elapsed_min);
        let day = self.world.day.max(1);
        let ledgers = self.world.last_day_ledgers.clone();
        if !ledgers.is_empty() {
            let _ = self.store.save_day(day, &ledgers);
        }
        tracing::info!(day = self.world.day, "主循环已停止");
    }

    // -----------------------------------------------------------------
    // LLM 两段式
    // -----------------------------------------------------------------

    /// 消费一层的一张机会，返回它供 `start_*` 绑定。
    ///
    /// 机会在 `take` 时进入机会板的 inflight 槽；是否真正发出请求由 `start_*` 决定。
    /// 这里不再往全局单槽里塞摘要——那正是串线的根源。
    fn capture_opportunity(&mut self, layer: AiLayer, now: u64) -> Option<Opportunity> {
        self.orchestrator.take_opportunity(layer, &self.world, now)
    }

    /// 把机会摘要转成追踪用的 JSON（绑定在 decision_id 上时调用一次）。
    fn opportunity_trigger(opp: &Opportunity, now: u64) -> serde_json::Value {
        serde_json::json!({
            "opportunity_id": opp.id,
            "reason": opp.reason.key(),
            "why": opp.reason.label(),
            "subject": opp.subject,
            "context": opp.context,
            "priority": opp.priority,
            "waited_min": now.saturating_sub(opp.created_min),
        })
    }

    /// 写一条决策追踪记录。**按 decision_id 精确取回机会**，不再靠全局单槽猜测。
    /// `request_id` 一并写入，使「机会 → 请求 → 决策」三者可核对。
    fn record_decision(
        &mut self,
        decision_id: u64,
        request_id: u64,
        mut fields: serde_json::Value,
    ) -> Option<u64> {
        let mut opportunity_id = None;
        if let Some(obj) = fields.as_object_mut() {
            obj.insert("decision_id".into(), serde_json::json!(decision_id));
            obj.insert("request_id".into(), serde_json::json!(request_id));
            if let Some(opp) = self.decision_opportunities.get(&decision_id).cloned() {
                opportunity_id = Some(opp.id);
                obj.insert("opportunity_id".into(), serde_json::json!(opp.id));
                let now = self.world.elapsed_min;
                obj.insert("trigger".into(), Self::opportunity_trigger(&opp, now));
            }
            obj.insert("at_min".into(), serde_json::json!(self.world.elapsed_min));
        }
        self.decision_log.insert(0, fields);
        const DECISION_LOG_CAP: usize = 64;
        if self.decision_log.len() > DECISION_LOG_CAP {
            self.decision_log.truncate(DECISION_LOG_CAP);
        }
        opportunity_id
    }

    /// 请求已有最终结局：写日志并按 opportunity_id 精确结束机会。
    fn complete_decision_link(
        &mut self,
        link: DecisionLink,
        layer: &'static str,
        verdict: OpportunityVerdict,
        note: impl Into<String>,
    ) {
        let opportunity_id = self
            .record_decision(
                link.decision_id,
                link.request_id,
                json!({
                    "layer": layer,
                    "source": "local",
                    "outcome": verdict.key(),
                    "note": note.into(),
                }),
            )
            .or((link.opportunity_id != 0).then_some(link.opportunity_id));
        if let Some(rec) = self
            .decision_log
            .iter_mut()
            .find(|r| r["decision_id"] == link.decision_id)
        {
            if let Some(obj) = rec.as_object_mut() {
                obj.insert("opportunity_id".into(), json!(link.opportunity_id));
            }
        }
        if let Some(opportunity_id) = opportunity_id {
            self.decision_opportunities.remove(&link.decision_id);
            self.orchestrator
                .finish_opportunity(opportunity_id, verdict, self.world.elapsed_min);
        }
        if self
            .pending_execution
            .is_some_and(|p| p.link.decision_id == link.decision_id)
        {
            self.pending_execution = None;
        }
    }

    /// 日志已经写好的即时终态：取回并移除精确关联，再结束机会。
    fn finish_recorded_decision(&mut self, decision_id: u64, verdict: OpportunityVerdict) {
        if let Some(opp) = self.decision_opportunities.remove(&decision_id) {
            self.orchestrator
                .finish_opportunity(opp.id, verdict, self.world.elapsed_min);
        }
    }

    /// 建议已通过校验，但真正的本地执行要等下一个 tick。
    fn defer_decision_execution(
        &mut self,
        link: DecisionLink,
        layer: &'static str,
        already_applied: u64,
    ) {
        self.pending_execution = Some(PendingExecution {
            link,
            layer,
            already_applied,
        });
    }

    /// 本地 tick 执行完毕：把「validated」改成真实 applied / execution_failed。
    fn complete_pending_execution(&mut self, layer: &'static str, newly_applied: u64) {
        let pending = match self.pending_execution {
            Some(p) if p.layer == layer => {
                self.pending_execution = None;
                p
            }
            _ => return,
        };
        let applied = pending.already_applied.saturating_add(newly_applied);
        let verdict = if applied > 0 {
            OpportunityVerdict::Applied
        } else {
            OpportunityVerdict::ExecutionFailed
        };
        if let Some(rec) = self
            .decision_log
            .iter_mut()
            .find(|r| r["decision_id"] == pending.link.decision_id)
        {
            if let Some(obj) = rec.as_object_mut() {
                obj.insert("outcome".into(), json!(verdict.key()));
                obj.insert("executed".into(), json!(applied));
            }
        }
        if let Some(opportunity_id) = self
            .decision_opportunities
            .get(&pending.link.decision_id)
            .map(|o| o.id)
        {
            self.orchestrator
                .finish_opportunity(opportunity_id, verdict, self.world.elapsed_min);
        }
        self.decision_opportunities
            .remove(&pending.link.decision_id);
    }

    /// 观察世界，登记 / 取消决策机会。**只读世界，不改任何状态**（除了机会板）。
    ///
    /// 这是「问题驱动」与旧「定时轮询」的分界：这里问的不是「到点了吗」，而是
    /// 「世界现在有没有值得判断的问题」。没有 → 机会板保持空 → 主循环里 AI 沉默；
    /// 有 → 登记一张带原因、对象、上下文的票据，交给编排器按冷却和预算放行。
    ///
    /// 触发条件全部取自已有的确定性模拟状态，不掷骰子、不碰墙钟：
    /// - 骑手：有待派单且有空闲骑手（真实接 / 拒 / 等权衡）；
    /// - 导演：待单积压达到显著规模，或世界长时间没有操作。
    ///
    /// Station 没有独立票据：运力失衡进入 Rider 请求的 `station` 上下文，
    /// `station_ops` 与骑手动作共享同一次请求、校验和执行链。
    /// 状态好转时主动 `cancel`，避免旧机会在过期前误触发。
    fn observe_opportunities(&mut self) {
        let now = self.world.elapsed_min;
        self.orchestrator.expire_opportunities(now);

        let pending = self.world.pending_orders();
        let idle = self.ai_roster();
        let backlog = pending.len();

        if backlog > 0 && !idle.is_empty() {
            // 用完整请求的实质字段做指纹，但剔除纯时钟与倒计时，避免 No-op
            // 仅因为时间推进就被重新询问。订单/骑手/天气/KPI 变化会换指纹。
            let mut req = BrainRequest::build(&self.world, &idle, &pending);
            req.sim.min = 0;
            req.sim.tick = 0;
            req.sim.peak = 0;
            for order in &mut req.orders {
                order.left = 0;
            }
            if let Some(station) = &mut req.station {
                // 平均等待随墙钟自然增长，不是新的运营问题；其余 KPI 变化算实质变化。
                station.avg_wait_min = 0.0;
            }
            let fingerprint = stable_fingerprint(&req);
            let station_note = req
                .station
                .as_ref()
                .filter(|s| s.imbalance)
                .map(|s| {
                    format!(
                        "；运力失衡 {} 单 / {} 空闲 / {} 活跃",
                        s.backlog, s.idle_riders, s.active_riders
                    )
                })
                .unwrap_or_default();
            let opp =
                Opportunity::new(OpportunityReason::RiderDispatchDilemma, "dispatch", now, 30)
                    .with_fingerprint(fingerprint)
                    .with_context(format!(
                        "待单 {backlog} / 空闲骑手 {}{station_note}",
                        idle.len()
                    ));
            self.orchestrator.submit_opportunity(opp);
        } else {
            self.orchestrator
                .cancel_opportunity(OpportunityReason::RiderDispatchDilemma, "dispatch");
        }

        // 导演层一次只观察一个最紧迫的问题，避免同一状态被两个原因连问两次。
        const SUPPLY_DEMAND_BACKLOG: usize = 6;
        const STAGNATION_MIN: u64 = 180;
        let mut director_req = WorldRequest::build(&self.world, &self.world_history);
        director_req.world.min = 0;
        director_req.world.wx_left = None;
        let director_fp = stable_fingerprint(&director_req);

        if backlog >= SUPPLY_DEMAND_BACKLOG {
            self.orchestrator
                .cancel_opportunity(OpportunityReason::DirectorStagnation, "world");
            let late = self.world.stats.orders_late;
            let opp = Opportunity::new(OpportunityReason::DirectorSupplyDemand, "world", now, 45)
                .with_fingerprint(director_fp)
                .with_context(format!("积压 {backlog} / 今日超时 {late}"));
            self.orchestrator.submit_opportunity(opp);
        } else {
            self.orchestrator
                .cancel_opportunity(OpportunityReason::DirectorSupplyDemand, "world");
            if now >= STAGNATION_MIN && now.saturating_sub(self.last_world_op_min) >= STAGNATION_MIN
            {
                let opp = Opportunity::new(OpportunityReason::DirectorStagnation, "world", now, 60)
                    .with_fingerprint(director_fp)
                    .with_context(format!(
                        "距上次世界操作 {} 分钟",
                        now.saturating_sub(self.last_world_op_min)
                    ));
                self.orchestrator.submit_opportunity(opp);
            } else {
                self.orchestrator
                    .cancel_opportunity(OpportunityReason::DirectorStagnation, "world");
            }
        }
    }

    /// 如果条件允许，占一层坑并把 HTTP 丢给后台。
    ///
    /// 「轮到哪一层」交给 [`AiOrchestrator::next_due_opportunistic`]：先看
    /// [`Self::observe_opportunities`] 登记的真实问题，再看冷却 / 预算 / 并发。
    /// 世界稳定时机会板为空，这里直接返回，AI 保持沉默。
    fn maybe_start_plan(&mut self) {
        if self.inflight.is_some() {
            return;
        }
        if !self.llm_allowed() {
            return;
        }
        // 托管模式「全停机」：连 LLM 都不调了，纯手动跑单。
        if self.host_mode == HostMode::Off {
            return;
        }
        // 先观察世界、刷新机会板。
        self.observe_opportunities();
        let now = self.world.elapsed_min;
        let due = self.orchestrator.next_due_opportunistic(&self.world, now);
        match due {
            Some(AiLayer::Director) => {
                let opp = self.capture_opportunity(AiLayer::Director, now);
                self.start_director(opp);
            }
            Some(AiLayer::Rider) if self.world.cfg.ai_batch_enabled => {
                let opp = self.capture_opportunity(AiLayer::Rider, now);
                self.start_rider(opp);
            }
            Some(AiLayer::Rider) => {
                self.orchestrator.skip_interval(AiLayer::Rider, &self.world);
            }
            // Station 没有独立请求；Customer / TaskJudge 是事件驱动，不经过机会板。
            Some(AiLayer::Station | AiLayer::Customer | AiLayer::TaskJudge) | None => {}
        }
    }

    /// 这一 tick 该交给 AI 代管的**真人**（喂给 [`TickInput::hosted_humans`]）。
    ///
    /// 判定只有 [`human::ai_should_drive`] 一条。名单**每 tick 现算、不缓存**：
    /// 玩家断线要立刻让 AI 接手，缓存一拍就会出现「玩家已经走了，骑手还杵着」。
    fn hosted_humans(&self) -> Vec<RiderId> {
        human::hosted_humans(&self.world, self.host_mode, |id| {
            self.hub.rider_conn_count(id) > 0
        })
    }

    /// 骑手层该给谁派单。
    ///
    /// 名单由 [`tick::ai_roster`] 算：**在线的真人一律让位**（玩家在操作），掉线的
    /// 真人只有在 AutoPilot 下才由 AI 接手——那是 `human/` 的判定，这里只把结论
    /// 翻成 `hosted_humans` 递下去。LLM 的 prompt 和算法兜底共用同一份名单，
    /// 否则「LLM 推荐的人」和「校验时合法的人」会对不上。
    fn ai_roster(&self) -> Vec<RiderId> {
        tick::ai_roster(
            &self.world,
            &TickInput {
                ai_off: self.host_mode == HostMode::Off,
                hosted_humans: self.hosted_humans(),
                ..Default::default()
            },
        )
    }

    /// 占骑手层的坑，组装一批动作 + 策略的请求。
    ///
    /// `opp` 是刚 take 的机会。**只有请求真的发出去了才绑定 decision_id**；
    /// 任何提前 return 的分支都要 abandon，否则机会会悬空、触发记录会串线。
    fn start_rider(&mut self, opp: Option<Opportunity>) {
        let opportunity_id = opp.as_ref().map(|o| o.id);
        let abandon = |app: &mut Self, o: Option<Opportunity>| {
            if let Some(o) = o {
                app.orchestrator
                    .abandon_opportunity(o.id, app.world.elapsed_min);
            }
        };
        if !self.llm_allowed() || !self.world.cfg.ai_batch_enabled {
            abandon(self, opp);
            return;
        }
        let idle = self.ai_roster();
        let pending = self.world.pending_orders();
        let prepared = match self.brain.prepare(&self.world, &idle, &pending) {
            Ok(p) => p,
            Err(outcome) => {
                self.last_brain_note = outcome.note;
                abandon(self, opp);
                return;
            }
        };
        if !self.orchestrator.begin(AiLayer::Rider, &self.world) {
            abandon(self, opp);
            return;
        }
        let tx = self.plan_tx.clone();
        let request_id = self.allocate_request_id();
        let decision_id = self.take_decision_id();
        let link = DecisionLink {
            request_id,
            decision_id,
            opportunity_id: opportunity_id.unwrap_or(0),
        };
        let handle = tokio::spawn(async move {
            let fetched = prepared.request().await;
            if tx
                .send(AiInbound::Rider {
                    request_id,
                    decision_id,
                    opportunity_id,
                    prepared,
                    fetched,
                })
                .is_err()
            {
                tracing::debug!("主循环已退出，丢弃这一轮 LLM 结果");
            }
        });
        if !self.register_request_linked(
            request_id,
            AiLayer::Rider,
            &handle,
            None,
            None,
            Some(link),
        ) {
            if let Some(o) = opp {
                self.orchestrator
                    .abandon_opportunity(o.id, self.world.elapsed_min);
            }
            return;
        }
        // 只有 register_request_linked 成功后才建立映射，杜绝「请求没发却串线」。
        if let Some(o) = opp {
            self.decision_opportunities.insert(decision_id, o);
        }
    }

    /// 占烽火台层的坑，组装世界参数请求。
    fn start_director(&mut self, opp: Option<Opportunity>) {
        let opportunity_id = opp.as_ref().map(|o| o.id);
        let abandon = |app: &mut Self, o: Option<Opportunity>| {
            if let Some(o) = o {
                app.orchestrator
                    .abandon_opportunity(o.id, app.world.elapsed_min);
            }
        };
        if !self.llm_allowed() {
            abandon(self, opp);
            return;
        }
        let history = self.world_history.clone();
        let prepared = match self.director.prepare(&self.world, &history) {
            Ok(p) => p,
            Err(outcome) => {
                self.last_brain_note = outcome.note;
                abandon(self, opp);
                return;
            }
        };
        if !self.orchestrator.begin(AiLayer::Director, &self.world) {
            abandon(self, opp);
            return;
        }
        let tx = self.plan_tx.clone();
        let request_id = self.allocate_request_id();
        let decision_id = self.take_decision_id();
        let link = DecisionLink {
            request_id,
            decision_id,
            opportunity_id: opportunity_id.unwrap_or(0),
        };
        let handle = tokio::spawn(async move {
            let fetched = prepared.request().await;
            if tx
                .send(AiInbound::Director {
                    request_id,
                    decision_id,
                    opportunity_id,
                    prepared,
                    fetched,
                })
                .is_err()
            {
                tracing::debug!("主循环已退出，丢弃这一轮 LLM 结果");
            }
        });
        if !self.register_request_linked(
            request_id,
            AiLayer::Director,
            &handle,
            None,
            None,
            Some(link),
        ) {
            if let Some(o) = opp {
                self.orchestrator
                    .abandon_opportunity(o.id, self.world.elapsed_min);
            }
            return;
        }
        if let Some(o) = opp {
            self.decision_opportunities.insert(decision_id, o);
        }
    }

    /// 分配一个决策 id。**单调递增**，控制台凭它否决某一条具体决策。
    fn take_decision_id(&mut self) -> u64 {
        let id = self.next_decision_id;
        self.next_decision_id += 1;
        id
    }

    /// 后台结果回来的统一入口，按层分发。
    fn on_ai(&mut self, ai: AiInbound) {
        match ai {
            AiInbound::Rider {
                request_id,
                decision_id,
                opportunity_id,
                prepared,
                fetched,
            } => self.on_plan(request_id, decision_id, opportunity_id, prepared, fetched),
            AiInbound::Director {
                request_id,
                decision_id,
                opportunity_id,
                prepared,
                fetched,
            } => self.on_world_plan(request_id, decision_id, opportunity_id, prepared, fetched),
        }
    }

    fn on_plan(
        &mut self,
        request_id: u64,
        decision_id: u64,
        opportunity_id: Option<u64>,
        prepared: PreparedPlan,
        fetched: PlanFetch,
    ) {
        if !self.finish_request(request_id, AiLayer::Rider) {
            return;
        }
        if !self.llm_allowed() || !self.world.cfg.ai_batch_enabled {
            self.complete_decision_link(
                DecisionLink {
                    request_id,
                    decision_id,
                    opportunity_id: opportunity_id.unwrap_or(0),
                },
                AiLayer::Rider.key(),
                OpportunityVerdict::Cancelled,
                "dispatch disabled before result was applied",
            );
            tracing::info!(
                request_id,
                "discarded Rider result after dispatch was disabled"
            );
            return;
        }
        // 校验必须针对**当下**的名单：这几秒里玩家可能刚连上线（AI 该让位），
        // 也可能刚掉线（AutoPilot 下该接手）。
        let idle = self.ai_roster();
        let pending = self.world.pending_orders();
        // 托管名单同样要**现算**：这一轮里真人可能刚掉线（AutoPilot 接手）
        // 或刚重连（AI 必须让位），用上一次 tick 的名单会替在线玩家做决定。
        let hosted = self.hosted_humans();
        let (outcome, plan) =
            self.brain
                .finish(prepared, fetched, &mut self.world, &idle, &pending, &hosted);
        self.last_brain_note = format!("[{}] {}", outcome.source.as_str(), outcome.note);

        // 编排器统一记账：No-op 是正常结论，不能算失败回退。
        if outcome.source == crate::llm::BrainSource::Fallback && !outcome.no_action {
            self.orchestrator.record_fallback(AiLayer::Rider);
        }
        if let Some(kind) = outcome.failure_kind {
            self.orchestrator.record_failure_kind(AiLayer::Rider, kind);
        }
        if outcome.no_action {
            self.orchestrator.record_no_action(AiLayer::Rider);
        }
        self.orchestrator.record_verdict(
            AiLayer::Rider,
            outcome.verdict.assignments.len() as u64,
            outcome.dropped.len() as u64,
        );

        let already_applied = outcome.policies.len() as u64
            + outcome.station_ops.iter().filter(|o| !o.deferred).count() as u64;
        let rider_verdict = if outcome.no_action {
            OpportunityVerdict::NoOp
        } else if outcome.source == crate::llm::BrainSource::Fallback {
            match outcome.failure_kind {
                Some(crate::llm::LlmFailureKind::Timeout) => OpportunityVerdict::TimedOut,
                Some(
                    crate::llm::LlmFailureKind::Provider | crate::llm::LlmFailureKind::RateLimited,
                ) => OpportunityVerdict::RequestFailed,
                Some(
                    crate::llm::LlmFailureKind::InvalidJson
                    | crate::llm::LlmFailureKind::InvalidResponse,
                ) => OpportunityVerdict::ExecutionFailed,
                None => OpportunityVerdict::ExecutionFailed,
            }
        } else if plan.is_some() || already_applied > 0 {
            OpportunityVerdict::Applied
        } else if !outcome.dropped.is_empty() {
            OpportunityVerdict::ExecutionFailed
        } else {
            OpportunityVerdict::NoOp
        };
        let link = DecisionLink {
            request_id,
            decision_id,
            opportunity_id: opportunity_id.unwrap_or(0),
        };
        let deferred = plan.is_some() && rider_verdict == OpportunityVerdict::Applied;
        let applied = outcome.verdict.assignments.len();
        let refused = outcome.verdict.refusals.len();
        self.record_decision(
            decision_id,
            request_id,
            json!({
                "layer": "rider",
                "source": outcome.source.as_str(),
                "note": outcome.note,
                "model": outcome.model,
                "latency_ms": outcome.latency_ms,
                "validated_assignments": applied,
                "refused": refused,
                "policies": outcome.policies.len(),
                "station_ops": outcome.station_ops.len(),
                "dropped": outcome.dropped.len(),
                "outcome": if deferred { "validated" } else { rider_verdict.key() },
            }),
        );
        if deferred {
            self.defer_decision_execution(link, "rider", already_applied);
        } else {
            self.finish_recorded_decision(decision_id, rider_verdict);
        }

        if outcome.source != crate::llm::BrainSource::Disabled {
            let stats = self.brain.stats();
            // 策略下发也一并推给控制端：这是「骑手行为为什么变了」的唯一解释
            let policies: Vec<_> = outcome
                .policies
                .iter()
                .map(|p| {
                    json!({
                        "rider": crate::sim::rider_key(p.rider),
                        "price": p.price.key(),
                        "cap": p.cap,
                        "mode": p.mode.map(|m| m.index()),
                        "why": p.why,
                    })
                })
                .collect();
            // 站长指令摘要：这是「为什么某个骑手被限单 / 下线了」的唯一解释
            let station_ops: Vec<_> = outcome
                .station_ops
                .iter()
                .map(|o| {
                    json!({
                        "op": o.op,
                        "rider": o.rider,
                        "detail": o.detail,
                        "why": o.why,
                        "deferred": o.deferred,
                    })
                })
                .collect();
            self.hub.send_to_control(&Envelope::new(
                "llm_brain",
                json!({
                    "decision_id": decision_id,
                    "layer": "rider",
                    "source": outcome.source.as_str(),
                    "note": outcome.note,
                    "model": outcome.model,
                    "latency_ms": outcome.latency_ms,
                    "assignments": outcome.verdict.assignments.len(),
                    // 拒单/观望是**有效决策**，必须和控制端看清，不能只报「0 条分配」。
                    "refusals": outcome
                        .verdict
                        .refusals
                        .iter()
                        .map(|r| {
                            json!({
                                "rider": crate::sim::rider_key(r.rider),
                                "order": r.order,
                                "kind": r.kind.as_str(),
                                "why": r.reason,
                            })
                        })
                        .collect::<Vec<_>>(),
                    // 与 `dropped_why` 同口径（两层合并后的条数），不能只数 tick 层。
                    "dropped": outcome.dropped.len(),
                    // 每一条被丢弃的意图都要能追到「谁 / 哪单 / 为什么」，
                    // 只给一个总数等于让「模型说了、平台没做」变成黑洞。
                    "dropped_why": outcome
                        .dropped
                        .iter()
                        .map(|d| {
                            json!({
                                "layer": d.layer.as_str(),
                                "rider": d.rider.map(crate::sim::rider_key),
                                "order": d.order,
                                "reason": d.reason.as_str(),
                            })
                        })
                        .collect::<Vec<_>>(),
                    "policies": policies,
                    "station_ops": station_ops,
                    "fingerprint": format!("{:016x}", outcome.fingerprint),
                    // 指纹命中：这一轮没花钱，决策复用了上一轮。
                    "cached": outcome.source == crate::llm::BrainSource::Cache,
                    "prompt": {
                        "riders": outcome.prompt_riders,
                        "orders": outcome.prompt_orders,
                        "bytes": outcome.prompt_bytes,
                    },
                    "trim": {
                        "riders": outcome.trim.trimmed_riders,
                        "orders": outcome.trim.trimmed_orders,
                        "remarks": outcome.trim.truncated_remarks,
                        "episodes": outcome.trim.trimmed_episodes,
                    },
                    "calls_today": self.brain.calls_today(),
                    "max_calls_per_day": self.brain.max_calls_per_day(),
                    "stats": {
                        "calls": stats.calls,
                        "failures": stats.failures,
                        "applied": stats.applied,
                        "dropped": stats.dropped,
                        "cached_hits": stats.cached_hits,
                        "policies_applied": stats.policies_applied,
                    },
                }),
            ));
        }

        if let Some(mut plan) = plan {
            plan.decision_id = decision_id;
            // tick 里的 run_ai 会再校验一次，然后把它变成真实指派。
            self.pending_plan = Some(plan);
            // 还没落地 —— 控制台在下一 tick 之前否决，这单就真不派了。
            self.pending_decision = Some((decision_id, "rider"));
        }

        // 站长的运营指令已经生效（cap / 下线 / 召回），推一条事件进统一决策流，
        // 让所有角色都看得见「站长今天在管什么」，也让人能顺手否决它。
        // 决策 id 用同一轮的：站长指令是搭骑手层这一轮车下来的。
        if !outcome.station_ops.is_empty() {
            let ops = outcome
                .station_ops
                .iter()
                .map(|o| AiOpBrief {
                    op: o.op,
                    target: o.rider.clone(),
                    detail: o.detail.clone(),
                    why: o.why.clone(),
                })
                .collect();
            self.publish(&[SimEvent::AiDecision {
                source: DecisionSource::Llm,
                layer: "station",
                assignments: Vec::new(),
                ops,
                decision_id,
                note: outcome.note.clone(),
            }]);
        }
    }

    /// 烽火台一轮回来了：校验通过的世界操作攒到下一 tick 落地。
    fn on_world_plan(
        &mut self,
        request_id: u64,
        decision_id: u64,
        opportunity_id: Option<u64>,
        prepared: PreparedWorldPlan,
        fetched: WorldFetch,
    ) {
        if !self.finish_request(request_id, AiLayer::Director) {
            return;
        }
        if !self.llm_allowed() {
            self.complete_decision_link(
                DecisionLink {
                    request_id,
                    decision_id,
                    opportunity_id: opportunity_id.unwrap_or(0),
                },
                AiLayer::Director.key(),
                OpportunityVerdict::Cancelled,
                "LLM disabled before result was applied",
            );
            tracing::info!(
                request_id,
                "discarded Director result after LLM was disabled"
            );
            return;
        }

        let outcome = self.director.finish(prepared, fetched, &self.world);
        self.last_brain_note = format!("[{}] {}", outcome.source.as_str(), outcome.note);

        if outcome.source == crate::llm::BrainSource::Fallback && !outcome.no_action {
            self.orchestrator.record_fallback(AiLayer::Director);
        }
        if let Some(kind) = outcome.failure_kind {
            self.orchestrator
                .record_failure_kind(AiLayer::Director, kind);
        }
        if outcome.no_action {
            self.orchestrator.record_no_action(AiLayer::Director);
        }
        let changes = outcome
            .ops
            .iter()
            .filter(|o| !matches!(o, ValidatedWorldOp::Narrate(_)))
            .count() as u64;
        self.orchestrator
            .record_verdict(AiLayer::Director, changes, outcome.dropped as u64);

        let director_verdict = if outcome.no_action {
            OpportunityVerdict::NoOp
        } else if outcome.source == crate::llm::BrainSource::Fallback {
            match outcome.failure_kind {
                Some(crate::llm::LlmFailureKind::Timeout) => OpportunityVerdict::TimedOut,
                Some(
                    crate::llm::LlmFailureKind::Provider | crate::llm::LlmFailureKind::RateLimited,
                ) => OpportunityVerdict::RequestFailed,
                Some(
                    crate::llm::LlmFailureKind::InvalidJson
                    | crate::llm::LlmFailureKind::InvalidResponse,
                ) => OpportunityVerdict::ExecutionFailed,
                None => OpportunityVerdict::ExecutionFailed,
            }
        } else if !outcome.ops.is_empty() {
            OpportunityVerdict::Applied
        } else if outcome.dropped > 0 {
            OpportunityVerdict::ExecutionFailed
        } else {
            OpportunityVerdict::NoOp
        };
        let link = DecisionLink {
            request_id,
            decision_id,
            opportunity_id: opportunity_id.unwrap_or(0),
        };
        let deferred = !outcome.ops.is_empty() && director_verdict == OpportunityVerdict::Applied;
        let narrates = outcome
            .ops
            .iter()
            .filter(|o| matches!(o, ValidatedWorldOp::Narrate(_)))
            .count();
        self.record_decision(
            decision_id,
            request_id,
            json!({
                "layer": "director",
                "source": outcome.source.as_str(),
                "note": outcome.note,
                "model": outcome.model,
                "latency_ms": outcome.latency_ms,
                "validated_ops": outcome.ops.len(),
                "world_changes": changes,
                "narrates": narrates,
                "dropped": outcome.dropped,
                "outcome": if deferred { "validated" } else { director_verdict.key() },
            }),
        );
        if deferred {
            self.defer_decision_execution(link, "director", 0);
        } else {
            self.finish_recorded_decision(decision_id, director_verdict);
        }

        if outcome.source != crate::llm::BrainSource::Disabled {
            let ops: Vec<_> = outcome
                .ops
                .iter()
                .map(|o| match o {
                    ValidatedWorldOp::SetWeather { weather, why } => json!({
                        "op": "set_weather",
                        "v": weather.code(),
                        "label": weather.label(),
                        "why": why,
                    }),
                    ValidatedWorldOp::SetCommission { rate, why } => json!({
                        "op": "set_commission",
                        "v": rate,
                        "why": why,
                    }),
                    ValidatedWorldOp::Narrate(text) => json!({
                        "op": "narrate",
                        "text": text,
                    }),
                })
                .collect();
            self.hub.send_to_control(&Envelope::new(
                "llm_world",
                json!({
                    "decision_id": decision_id,
                    "layer": "director",
                    "source": outcome.source.as_str(),
                    "note": outcome.note,
                    "model": outcome.model,
                    "latency_ms": outcome.latency_ms,
                    "ops": ops,
                    "narrate": outcome.narrate,
                    "dropped": outcome.dropped,
                }),
            ));
        }

        if !outcome.ops.is_empty() {
            self.pending_world_ops = outcome.ops;
            // 世界操作下一 tick 才落地 —— 之前都还能撤。
            self.pending_decision = Some((decision_id, "director"));
        }
    }

    /// 把上一轮烽火台拿到的世界操作落地。
    ///
    /// **这是烽火台唯一能改到世界的地方**——它只动全局参数（天气 / 佣金）与旁白，
    /// 永远碰不到具体的人和单。
    fn apply_pending_world_ops(&mut self) -> u64 {
        if self.pending_world_ops.is_empty() {
            return 0;
        }
        let ops = std::mem::take(&mut self.pending_world_ops);
        let mut events: Vec<SimEvent> = Vec::new();

        for op in ops {
            match op {
                ValidatedWorldOp::SetWeather { weather, why } => {
                    // 烽火台下的天气是有期限的覆盖，到期交还剧本；
                    // 控制端手动改天气走 `set_weather`，不纳入这套机制。
                    if self.world.set_weather_override(weather, why.clone()) {
                        events.push(SimEvent::WeatherChanged {
                            weather,
                            label: weather.label(),
                            speed_factor: weather.speed_factor(),
                            rain_bonus_cents: weather.rain_bonus_cents(),
                        });
                        self.world_history
                            .push(format!("set_weather={} ({why})", weather.code()));
                        self.last_world_op_min = self.world.elapsed_min;
                    }
                }
                ValidatedWorldOp::SetCommission { rate, why } => {
                    self.world.cfg.commission_rate = rate;
                    events.push(SimEvent::ConfigChanged {
                        speed_multiplier: self.world.cfg.speed_multiplier,
                        commission_rate: rate,
                        weather: self.world.weather,
                    });
                    self.world_history
                        .push(format!("set_commission={rate:.2} ({why})"));
                    self.last_world_op_min = self.world.elapsed_min;
                }
                ValidatedWorldOp::Narrate(text) => {
                    events.push(SimEvent::Narration {
                        layer: "director",
                        text,
                    });
                }
            }
        }

        // 历史只留最近 12 条，够下一轮 prompt 参考即可。
        if self.world_history.len() > 12 {
            let drop = self.world_history.len() - 12;
            self.world_history.drain(0..drop);
        }

        self.publish(&events);
        events.len() as u64
    }

    // -----------------------------------------------------------------
    // 来自 socket 的消息
    // -----------------------------------------------------------------

    fn on_inbound(&mut self, msg: Inbound) {
        match msg {
            Inbound::Open { conn_id, tx } => {
                if self.hub.len() >= self.opts.max_connections {
                    tracing::warn!(conn_id, "连接数已达上限，拒绝接入");
                    // 丢掉发送端 → ws 写任务结束 → socket 关闭
                    drop(tx);
                    return;
                }
                self.hub.register(conn_id, Role::Spectator, "", tx);
            }
            Inbound::BadFrame {
                conn_id,
                code,
                message,
            } => {
                tracing::debug!(conn_id, %message, "收到无法解析的帧");
                self.hub.send_error(conn_id, code, &message);
            }
            Inbound::Closed { conn_id } => self.on_closed(conn_id),
            Inbound::Msg { conn_id, msg } => self.on_client(conn_id, msg),
            Inbound::Rpc { req, reply } => {
                let result = self.handle_rpc(req);
                // HTTP 那头可能已经超时走人了，发不出去很正常
                let _ = reply.send(result);
            }
        }
    }

    // -----------------------------------------------------------------
    // 来自 HTTP 控制接口的调用
    // -----------------------------------------------------------------

    /// 执行一次远程调用。**规则全在这里**，`net::api` 只负责搬运。
    ///
    /// 和 WS 控制端的差别只有一个：没有连接可回 `ack`，结果直接当返回值。
    /// 事件照常广播——控制台（烽火台）看到的东西与手点按钮完全一致。
    fn handle_rpc(&mut self, req: RpcRequest) -> RpcReply {
        match req {
            RpcRequest::State => Ok(self.rpc_state()),
            RpcRequest::Dispatch(items) => self.rpc_dispatch(items),
            RpcRequest::Reassign(items) => self.rpc_reassign(items),
            RpcRequest::SetConfig(patch) => self.rpc_set_config(&patch),
            RpcRequest::SetRiderOnline { rider_id, online } => {
                self.rpc_set_online(rider_id, online)
            }
            RpcRequest::SetRiderPosition { rider_id, lat, lng } => {
                self.rpc_set_position(rider_id, lat, lng)
            }
            RpcRequest::AiState => Ok(self.ai_state()),
            RpcRequest::SetAi(patch) => self.rpc_set_ai(&patch),
            RpcRequest::RejectAi { decision_id } => self.rpc_reject_ai(decision_id),
            RpcRequest::Accounts => Ok(self.rpc_accounts()),
            RpcRequest::SetJoinAddr { addr } => self.rpc_set_join_addr(addr.as_deref()),
            RpcRequest::CreateAccount { name, password } => {
                self.rpc_create_account(&name, password)
            }
            RpcRequest::SetAccountPassword { name, password } => {
                self.rpc_set_account_password(&name, password)
            }
            RpcRequest::DeleteAccount { name } => self.rpc_delete_account(&name),
            RpcRequest::Activities => Ok(self.rpc_activities()),
            RpcRequest::CreateActivity {
                title,
                target_orders,
                reward_cents,
            } => self.rpc_create_activity(&title, target_orders, reward_cents),
            RpcRequest::SetActivityActive { id, active } => {
                self.rpc_set_activity_active(id, active)
            }
            RpcRequest::DeleteActivity { id } => self.rpc_delete_activity(id),
            RpcRequest::Notice => Ok(self.rpc_notice()),
            RpcRequest::SetNotice {
                title,
                body,
                activity_id,
            } => self.rpc_set_notice(&title, &body, activity_id),
            RpcRequest::ClearNotice => self.rpc_clear_notice(),
        }
    }

    // ---------------------------------------------------------------------
    // 平台活动（烽火台）
    // ---------------------------------------------------------------------

    fn rpc_activities(&self) -> Value {
        json!({ "activities": self.world.activities })
    }

    /// 建活动。**达成后自动入账**，不需要骑手点领取。
    fn rpc_create_activity(
        &mut self,
        title: &str,
        target_orders: u32,
        reward_cents: i64,
    ) -> RpcReply {
        let title = title.trim();
        if title.is_empty() {
            return Err(ApiError::bad_request("活动标题不能为空"));
        }
        if title.chars().count() > 40 {
            return Err(ApiError::bad_request("活动标题最多 40 个字"));
        }
        if target_orders == 0 {
            // 0 单意味着活动一建好，所有在线骑手下一单就达标——纯送钱。
            return Err(ApiError::bad_request("目标单数必须大于 0"));
        }
        if !(0..=10_000_000).contains(&reward_cents) {
            return Err(ApiError::bad_request("奖金需在 0..=100000 元之间"));
        }
        let id = crate::sim::activity::create(&mut self.world, title, target_orders, reward_cents);
        // 快照只在连接时发，活动列表必须单独广播，否则骑手要重连才看得见。
        self.publish_activities_changed();
        Ok(json!({ "id": id }))
    }

    fn rpc_set_activity_active(&mut self, id: u32, active: bool) -> RpcReply {
        if !crate::sim::activity::set_active(&mut self.world, id, active) {
            return Err(ApiError::conflict(
                "ACTIVITY_NOT_FOUND",
                format!("没有 id={id} 的活动"),
            ));
        }
        self.publish_activities_changed();
        Ok(json!({ "id": id, "active": active }))
    }

    fn rpc_delete_activity(&mut self, id: u32) -> RpcReply {
        if !crate::sim::activity::remove(&mut self.world, id) {
            return Err(ApiError::conflict(
                "ACTIVITY_NOT_FOUND",
                format!("没有 id={id} 的活动"),
            ));
        }
        self.publish_activities_changed();
        Ok(json!({ "id": id, "deleted": true }))
    }

    /// 把当前活动定义推给所有人（骑手端 + 控制端）。
    fn publish_activities_changed(&mut self) {
        let activities = self.world.activities.clone();
        self.publish(&[crate::sim::event::SimEvent::ActivitiesChanged { activities }]);
    }

    // ---------------------------------------------------------------------
    // 首页通知（烽火台）
    // ---------------------------------------------------------------------

    fn rpc_notice(&self) -> Value {
        json!({ "notice": self.world.notice })
    }

    /// 写（覆盖）首页通知。只有一条，所以没有「新建」，永远是在改这一条。
    ///
    /// 允许关联一个**已存在**的活动（下架的也允许——可以先备课再上架）。
    /// 不存在的 id 直接拒绝，免得骑手点开看到一句「活动找不到了」。
    fn rpc_set_notice(&mut self, title: &str, body: &str, activity_id: Option<u32>) -> RpcReply {
        let title = title.trim();
        if title.is_empty() {
            return Err(ApiError::bad_request("通知标题不能为空"));
        }
        if title.chars().count() > 40 {
            return Err(ApiError::bad_request("通知标题最多 40 个字"));
        }
        let body = body.trim();
        if body.is_empty() {
            return Err(ApiError::bad_request(
                "通知正文不能为空；不想再显示就清空通知",
            ));
        }
        if body.chars().count() > 500 {
            return Err(ApiError::bad_request("通知正文最多 500 个字"));
        }
        if let Some(id) = activity_id
            && !self.world.activities.iter().any(|a| a.id == id)
        {
            return Err(ApiError::conflict(
                "ACTIVITY_NOT_FOUND",
                format!("没有 id={id} 的活动"),
            ));
        }
        let notice = crate::sim::notice::set(&mut self.world, title, body, activity_id);
        self.publish_notice_changed();
        Ok(json!({ "notice": notice }))
    }

    fn rpc_clear_notice(&mut self) -> RpcReply {
        let cleared = crate::sim::notice::clear(&mut self.world);
        // 即使本来就是空的也广播：多个控制端同时开着时，让它们一起回到一致状态。
        self.publish_notice_changed();
        Ok(json!({ "cleared": cleared }))
    }

    fn publish_notice_changed(&mut self) {
        let notice = self.world.notice.clone();
        self.publish(&[crate::sim::event::SimEvent::NoticeChanged { notice }]);
    }

    /// 烽火台「骑手接入」面板要的全部东西：名单 + 手机可达地址。
    ///
    /// 一次给全，因为面板打开就要用——分两个接口只会多一次往返，还会出现
    /// 「名单新、地址旧」的中间态。
    fn rpc_accounts(&self) -> Value {
        let accounts: Vec<Value> = self
            .store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let body = self.world.human_rider_named(&a.name);
                json!({
                    "name": a.name,
                    "created_at": a.created_at,
                    "updated_at": a.updated_at,
                    // 有身体 = 这一局里进过场；在线 = 身体在场上跑
                    "rider_id": body,
                    "rider_key": body.map(rider_key),
                    "online": body.and_then(|id| self.world.rider(id)).map(|r| r.online),
                })
            })
            .collect();
        self.with_join_hosts(json!({ "accounts": accounts }))
    }

    /// 换「手机该连哪儿」。`None` / 空串 = 清掉临时值，回到环境变量或自动探测。
    ///
    /// **只存在内存里**：服务端一重启就没了（2026-10-17 拍板）。这是有意的——
    /// Cloudflared 每次启动给的域名都不一样，把它写进库反而会让下次启动
    /// 拿着一个已经死掉的域名去生成二维码。
    ///
    /// 地址不合法的输入**直接拒**：静默接受会让管理员对着一张连不上的二维码
    /// 排查半天，而他刚填的东西就在眼前。
    fn rpc_set_join_addr(&mut self, addr: Option<&str>) -> RpcReply {
        let raw = addr.map(str::trim).filter(|s| !s.is_empty());
        if let Some(raw) = raw {
            validate_join_addr(raw, self.listen_port()).map_err(ApiError::bad_request)?;
        }
        self.join_addr = raw.map(str::to_string);
        tracing::info!(addr = ?self.join_addr, "烽火台改了骑手接入地址（只在本次运行内有效）");
        Ok(self.with_join_hosts(json!({ "ok": true })))
    }

    /// 建号。`password` 缺省就生成一个——管理员不该被迫想密码。
    ///
    /// 返回里带**明文密码和二维码**：库里只有哈希，所以这是唯一一次机会。
    /// 骑手改完密码后旧二维码就失效了（密码变了），不用额外的撤销机制。
    fn rpc_create_account(&mut self, raw_name: &str, password: Option<String>) -> RpcReply {
        let Some(name) = crate::auth::normalize_name(raw_name) else {
            return Err(ApiError::bad_request("骑手名字不能是空的"));
        };
        let password = match password.filter(|p| !p.is_empty()) {
            Some(p) => {
                crate::auth::check_password(&p).map_err(ApiError::bad_request)?;
                p
            }
            None => crate::auth::random_password(),
        };
        let hash = crate::auth::hash_password(&password)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, code::INTERNAL, e))?;

        let created = self
            .store
            .create_account(&name, &hash)
            .map_err(|e| Self::db_error("建号", e))?;
        if !created {
            return Err(ApiError::conflict(
                code::BAD_CREDENTIALS,
                format!("「{name}」已经有号了；要改密码就点重置"),
            ));
        }
        tracing::info!(%name, "烽火台建了号");
        Ok(self.account_join_payload(&name, &password))
    }

    /// 改 / 重置密码。账号必须已经存在——建号请走 [`App::rpc_create_account`]。
    fn rpc_set_account_password(&mut self, raw_name: &str, password: Option<String>) -> RpcReply {
        let Some(name) = crate::auth::normalize_name(raw_name) else {
            return Err(ApiError::bad_request("骑手名字不能是空的"));
        };
        if self.store.account(&name).unwrap_or(None).is_none() {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                code::NO_ACCOUNT,
                format!("「{name}」还没有号"),
            ));
        }
        let password = match password.filter(|p| !p.is_empty()) {
            Some(p) => {
                crate::auth::check_password(&p).map_err(ApiError::bad_request)?;
                p
            }
            None => crate::auth::random_password(),
        };
        let hash = crate::auth::hash_password(&password)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, code::INTERNAL, e))?;
        self.store
            .set_account_password(&name, &hash)
            .map_err(|e| Self::db_error("改密码", e))?;
        tracing::info!(%name, "烽火台重置了密码");
        Ok(self.account_join_payload(&name, &password))
    }

    fn rpc_delete_account(&mut self, raw_name: &str) -> RpcReply {
        // 账号名按规范化后的形式存。建号 / 改密都规范化了，删号不规范化就会
        // 出现「建了删不掉」——名字里多个空格就删不着。
        let name = crate::auth::normalize_name(raw_name).unwrap_or_else(|| raw_name.to_string());
        let deleted = self
            .store
            .delete_account(&name)
            .map_err(|e| Self::db_error("删号", e))?;
        if deleted {
            tracing::info!(%name, "烽火台删了号");
        }
        Ok(json!({ "name": name, "deleted": deleted }))
    }

    /// 一条「扫码即登录」的全部材料：地址 + 连接串 + 二维码。
    fn account_join_payload(&self, name: &str, password: &str) -> Value {
        let mut payload = json!({ "name": name, "password": password });
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("join".to_string(), self.join_info(name, password));
        }
        self.with_join_hosts(payload)
    }

    fn join_info(&self, name: &str, password: &str) -> Value {
        let Some((host, port)) = self.primary_join_addr() else {
            return Value::Null;
        };
        let info = crate::net::join::JoinInfo::new(host, port, name, password)
            .with_url(self.public_join_url());
        match info.qr_svg() {
            Ok(svg) => json!({
                "ws_url": info.ws_url(),
                "uri": info.login_uri(),
                "qr_svg": svg,
            }),
            Err(e) => {
                tracing::warn!(%name, "二维码没画出来：{e}");
                json!({ "ws_url": info.ws_url(), "uri": info.login_uri(), "qr_svg": Value::Null })
            }
        }
    }

    /// 管理员配的「手机该连哪儿」：运行时临时值 > 完整 URL > 纯主机。
    ///
    /// 三个都没配时返回 `None`，交给 [`crate::net::join::reachable_hosts`] 自己探。
    /// 烽火台那条排第一，是因为它存在的意义就是「不重启换 Cloudflared 域名」——
    /// 排在环境变量后面就永远改不动。
    fn configured_join_addr(&self) -> Option<&str> {
        [
            self.join_addr.as_deref(),
            self.opts.public_url.as_deref(),
            self.opts.public_addr.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
    }

    /// 监听端口。还没 `serve()` 起来时按 8080 算，与 [`App::join_hosts`] 一致。
    fn listen_port(&self) -> u16 {
        self.bound.map(|b| b.port()).unwrap_or(8080)
    }

    /// 配了完整 URL 时返回规范化的那条（`wss://host:port/path`），否则 `None`。
    fn public_join_url(&self) -> Option<String> {
        let raw = self.configured_join_addr()?;
        if !raw.contains("://") {
            return None;
        }
        crate::net::join::normalize_public_url(raw, self.listen_port())
    }

    /// 手机可达地址列表，主推的排第一。
    ///
    /// 还没 `serve()` 起来时（单测里的 App）没有监听地址，按 `127.0.0.1:8080` 算。
    fn join_hosts(&self) -> Vec<String> {
        let bound = self
            .bound
            .unwrap_or_else(|| "127.0.0.1:8080".parse().expect("字面量地址"));
        crate::net::join::reachable_hosts(bound, self.configured_join_addr())
    }

    fn primary_join_addr(&self) -> Option<(String, u16)> {
        let host = self.join_hosts().into_iter().next()?;
        crate::net::join::authority_host_port(&host, self.listen_port())
    }

    fn with_join_hosts(&self, mut payload: Value) -> Value {
        let hosts = self.join_hosts();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("hosts".to_string(), json!(hosts));
            obj.insert("primary_host".to_string(), json!(hosts.first()));
            // 烽火台拿它回显输入框：`addr` 是当前生效的配置（可能来自环境变量），
            // `addr_override` 区分「运行时临时设的」与「环境变量定的」——
            // 前者才允许「恢复自动探测」清掉。
            obj.insert(
                "addr".to_string(),
                json!(self.configured_join_addr().map(str::to_string)),
            );
            obj.insert("addr_override".to_string(), json!(self.join_addr.is_some()));
        }
        payload
    }

    /// 控制端视角的完整快照 + 服务器上下文。外部工具靠它挑人挑单。
    fn rpc_state(&self) -> serde_json::Value {
        let mut snap = render_snapshot(&self.world, Role::Control, self.world.elapsed_min);
        if let Some(obj) = snap.as_object_mut() {
            obj.insert(
                "server_info".to_string(),
                server_info(&self.world, &self.hub.stats(), self.llm_enabled(), false),
            );
        }
        snap
    }

    /// 批量派单。**一条失败不挡后面的**——外部工具一次能拿到全部结果。
    fn rpc_dispatch(&mut self, items: Vec<DispatchItem>) -> RpcReply {
        let mut results = Vec::with_capacity(items.len());
        let mut events = Vec::new();
        let mut decisions = Vec::new();
        let mut applied = 0u32;

        for item in items {
            let order_id = item.order_id;
            let Some(rider_id) = item.rider() else {
                results.push(json!({
                    "order_id": order_id,
                    "ok": false,
                    "code": "RIDER_NOT_FOUND",
                    "message": "rider_id 无法解析（用数字 3 或字符串 \"r3\"）",
                }));
                continue;
            };

            match scheduler::assign_forced(&mut self.world, order_id, rider_id, item.mode) {
                Ok(mut assignment) => {
                    if let Some(reason) = item
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                    {
                        assignment.reason = reason.to_string();
                    }
                    events.extend(self.claim_events(&assignment));
                    decisions.push(assignment.to_event());
                    applied += 1;
                    results.push(json!({
                        "order_id": order_id,
                        "rider_id": rider_id,
                        "rider_key": crate::sim::rider_key(rider_id),
                        "ok": true,
                        "planned_minutes": assignment.plan.total_min(),
                        "reason": assignment.reason,
                    }));
                }
                Err(e) => results.push(json!({
                    "order_id": order_id,
                    "rider_id": rider_id,
                    "rider_key": crate::sim::rider_key(rider_id),
                    "ok": false,
                    "code": e.code(),
                    "message": e.message(),
                })),
            }
        }

        if !decisions.is_empty() {
            events.push(SimEvent::AiDecision {
                source: DecisionSource::Manual,
                layer: "manual",
                assignments: decisions,
                ops: Vec::new(),
                decision_id: 0,
                note: "外部接口派单".to_string(),
            });
        }
        if !events.is_empty() {
            self.publish(&events);
        }

        let failed = results.len() as u32 - applied;
        Ok(json!({ "applied": applied, "failed": failed, "results": results }))
    }

    /// 外部接口改派（`POST /api/reassign`）。
    ///
    /// 与派单分开：派单只能动大厅里无主的单，改派只能动**别人手上还没取餐**的单。
    /// 两者的失败原因也不一样（`ALREADY_CLAIMED` vs `WRONG_PHASE`），
    /// 合成一个接口会让调用方分不清自己错在哪。
    fn rpc_reassign(&mut self, items: Vec<DispatchItem>) -> RpcReply {
        let mut results = Vec::with_capacity(items.len());
        let mut events = Vec::new();
        let mut decisions = Vec::new();
        let mut applied = 0u32;

        for item in items {
            let order_id = item.order_id;
            let Some(rider_id) = item.rider() else {
                results.push(json!({
                    "order_id": order_id,
                    "ok": false,
                    "code": "RIDER_NOT_FOUND",
                    "message": "rider_id 无法解析（用数字 3 或字符串 \"r3\"）",
                }));
                continue;
            };

            match scheduler::reassign(&mut self.world, order_id, rider_id, item.mode) {
                Ok(mut out) => {
                    if let Some(reason) = item
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                    {
                        out.assignment.reason = reason.to_string();
                    }
                    events.extend(self.reassign_events(&out));
                    decisions.push(out.assignment.to_event());
                    applied += 1;
                    results.push(json!({
                        "order_id": order_id,
                        "rider_id": rider_id,
                        "rider_key": crate::sim::rider_key(rider_id),
                        "from_rider_id": out.from_rider,
                        "from_rider_key": crate::sim::rider_key(out.from_rider),
                        "from_phase": out.phase,
                        "ok": true,
                        "planned_minutes": out.assignment.plan.total_min(),
                        "reason": out.assignment.reason,
                    }));
                }
                Err(e) => results.push(json!({
                    "order_id": order_id,
                    "rider_id": rider_id,
                    "rider_key": crate::sim::rider_key(rider_id),
                    "ok": false,
                    "code": e.code(),
                    "message": e.message(),
                })),
            }
        }

        if !decisions.is_empty() {
            events.push(SimEvent::AiDecision {
                source: DecisionSource::Manual,
                layer: "manual",
                assignments: decisions,
                ops: Vec::new(),
                decision_id: 0,
                note: "外部接口改派".to_string(),
            });
        }
        if !events.is_empty() {
            self.publish(&events);
        }

        let failed = results.len() as u32 - applied;
        Ok(json!({ "applied": applied, "failed": failed, "results": results }))
    }

    /// `set_config` 的前置校验：只对**必须报错**的字段做检查。
    ///
    /// 老字段（抢单窗口、背单上限…）仍然走 `apply_config_patch` 里的 clamp，
    /// 不挪到这里——那会连带改变既有行为与控制台预期。
    fn validate_patch(p: &crate::net::ConfigPatch) -> Result<(), String> {
        if let Some(v) = p.dispatch_radius_km {
            crate::sim::dispatch::validate_radius_km(v)?;
        }
        if let Some(v) = p.recommend_percent
            && v > 100
        {
            return Err(format!("推荐概率需在 0~100 之间，收到 {v}"));
        }
        // 压单时长：越界同样报错。0 = 关闭，60 是上限（再长就成了囤单，
        // 单子会在进大厅前先超时）。
        if let Some(v) = p.hold_minutes
            && v > crate::sim::config::HOLD_MINUTES_MAX
        {
            return Err(format!(
                "压单时长需在 0~{} 分钟之间，收到 {v}",
                crate::sim::config::HOLD_MINUTES_MAX
            ));
        }
        Ok(())
    }

    /// WS `set_config` 的实际应用段。抽出来只是为了让上面那个分支
    /// 不用把 `control` 的闭包嵌在 if/else 里——嵌进去会很难读。
    fn apply_set_config(&mut self, conn_id: ConnId, role: Role, patch: crate::net::ConfigPatch) {
        self.control(conn_id, role, "set_config", |app| {
            // 调用方已经校验过半径，这里理论上不会失败；
            // 仍然按 Result 走一遍，是为了让"校验"只有 apply_config_patch 一个入口。
            let Ok(changed) = app.apply_config_patch(&patch) else {
                return None;
            };
            for id in changed {
                if let Some(ev) = scheduler::state_event(&app.world, id) {
                    app.outbox.push(ev);
                }
            }
            serde_json::to_value(app.world.config_view()).ok()
        });
    }

    /// 与 WS 的 `set_config` 走同一套夹取逻辑。
    fn rpc_set_config(&mut self, patch: &crate::net::ConfigPatch) -> RpcReply {
        let changed = match self.apply_config_patch(patch) {
            Ok(v) => v,
            // 400 而不是 500：这是调用方参数错了，不是服务端故障。
            Err(msg) => return Err(ApiError::bad_request(msg)),
        };
        let events: Vec<SimEvent> = changed
            .into_iter()
            .filter_map(|id| scheduler::state_event(&self.world, id))
            .collect();
        if !events.is_empty() {
            self.publish(&events);
        }
        self.broadcast_config_changed();
        match serde_json::to_value(self.world.config_view()) {
            Ok(v) => Ok(v),
            Err(e) => Err(ApiError::internal(format!("配置序列化失败：{e}"))),
        }
    }

    fn rpc_set_online(&mut self, rider_id: RiderId, online: bool) -> RpcReply {
        match scheduler::set_online(&mut self.world, rider_id, online) {
            Ok(events) => {
                self.publish(&events);
                self.broadcast_config_changed();
                Ok(json!({ "rider_id": rider_id, "online": online }))
            }
            Err(e) => Err(ApiError::conflict(e.code(), e.message())),
        }
    }

    /// WS 侧的 [`ClientMessage::SetPosition`]：手机 GPS 上报，校准自己的坐标。
    ///
    /// 与 HTTP 的 [`Self::rpc_set_position`] 同一个语义（只改坐标、不动状态机），
    /// 区别是骑手身份来自连接本身——**收不到别人的坐标**，不需要控制端令牌。
    fn do_set_position(&mut self, conn_id: ConnId, rid: RiderId, lat: f64, lng: f64) {
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
            self.hub.send_ack(
                conn_id,
                &Ack::err(
                    "set_position",
                    code::BAD_REQUEST,
                    format!("坐标越界：lat={lat} lng={lng}"),
                ),
            );
            return;
        }
        // 先取墙钟：等下 `rider_mut` 会独占借用 `self.world`，
        // 那时再读 `wall_ms` 就借不到了。
        let now = self.world.wall_ms;
        let Some(r) = self.world.rider_mut(rid) else {
            self.hub.send_ack(
                conn_id,
                &Ack::err("set_position", code::BAD_REQUEST, "骑手不存在"),
            );
            return;
        };
        r.report_position(crate::sim::geo::LatLng { lat, lng }, now);
        self.hub.send_ack(conn_id, &Ack::ok("set_position"));
    }

    /// 校准骑手坐标。**只改位置，不动状态机**——阶段与手上单保持原样，
    /// 所以骑手仍得自己按流程走到店、按流程送达，不会跳过 `arrive_shop`。
    ///
    /// 坐标范围在 HTTP 层已校验，这里再兜一次：RPC 也能从 WS 进来，
    /// 绕开 HTTP 层的检查。一个越界经度会让 haversine 算出天文数字，
    /// 把路线长度、时薪、承诺时限全带崩，而且**不会报错**——所以宁可拒。
    fn rpc_set_position(&mut self, rider_id: RiderId, lat: f64, lng: f64) -> RpcReply {
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
            return Err(ApiError::bad_request(format!(
                "坐标越界：lat={lat} lng={lng}"
            )));
        }
        let now = self.world.wall_ms;
        let Some(r) = self.world.rider_mut(rider_id) else {
            return Err(ApiError::bad_request(format!(
                "没有 id 为 {rider_id} 的骑手"
            )));
        };
        r.report_position(crate::sim::geo::LatLng { lat, lng }, now);
        Ok(json!({
            "rider_id": rider_id,
            "lat": lat,
            "lng": lng,
            // 明说「只改了坐标」，调用方才知道状态机没被动过。
            "note": "只校准了坐标，阶段与手持单未改动",
        }))
    }

    fn on_closed(&mut self, conn_id: ConnId) {
        let role = self.hub.role_of(conn_id);
        self.hub.unregister(conn_id);

        // 真人骑手的最后一个连接断开 → 自动下线（手上还有单时不允许，忽略失败）
        if let Some(Role::Rider(rid)) = role
            && self.hub.rider_conn_count(rid) == 0
        {
            tracing::info!(rider_id = rid, "骑手连接全部断开");
            if let Ok(events) = scheduler::set_online(&mut self.world, rid, false) {
                self.publish(&events);
            }
            // 手上有单：保持在线，等单送完
        }
        self.push_server_info();
    }

    /// 客户端消息总入口。**只做分流，不干活。**
    ///
    /// 三个分支按「谁能发」划分，不按消息类型划分——因为权限边界才是这里
    /// 最容易出错的地方：漏掉一次 `role.rider_id()` 或 `self.control()`
    /// 就是越权（观战端能抢单、控制端能改配置）。分流写在一处、
    /// 每处内部再 match，新增消息只要放进正确的那个方法就自带正确权限。
    fn on_client(&mut self, conn_id: ConnId, msg: ClientMessage) {
        use ClientMessage as M;

        // ---- 握手闸门：第一条必须是 hello ----
        if !self.hub.is_ready(conn_id) {
            return match msg {
                M::Hello {
                    token,
                    rider_name,
                    password,
                    protocol_version,
                } => self.do_hello(conn_id, token, rider_name, password, protocol_version),
                _ => self
                    .hub
                    .send_error(conn_id, code::HELLO_REQUIRED, "第一条消息必须是 hello"),
            };
        }

        let Some(role) = self.hub.role_of(conn_id) else {
            return;
        };

        // 分流只做「消息族」判断，具体的字段解构留给各方法内部。
        // **不用 or-pattern列举具体变体**：这些变体的字段各不相同
        // （order_id / online / mode / patch），Rust 要求 or-pattern 各分支
        // 绑定一致，硬凑可读性反而更差。
        match msg {
            // ---- 骑手动作：全部要 `role.rider_id()``----
            M::Claim { .. }
            | M::Reject { .. }
            | M::AcceptAssign { .. }
            | M::Urge { .. }
            | M::ReportIncident { .. }
            | M::ArriveShop { .. }
            | M::ArriveCustomer { .. }
            | M::Deliver { .. }
            | M::SetOnline { .. }
            | M::SetSpeedMode { .. }
            | M::SetPosition { .. }
            | M::TaskMessage { .. }
            | M::ChatSay { .. }
            | M::ChatPreset { .. }
            | M::ChangePassword { .. } => self.rider_action(conn_id, role, msg),

            // ---- 其余（控制端 + 杂项）----
            _ => self.control_or_misc(conn_id, role, msg),
        }
    }

    /// 骑手动作。**每一条都必须先过 `role.rider_id()`**。
    ///
    /// 单独成方法是为了让「这条消息要骑手身份」这件事在函数入口就成立——
    /// 审阅时只需确认这个方法里每个分支都拿得到 `rid`。
    fn rider_action(&mut self, conn_id: ConnId, role: Role, msg: ClientMessage) {
        use ClientMessage as M;

        // 一次性取骑手 id：拿不到就整组拒绝。这比每个分支各写一遍
        // `match role.rider_id() { Some(..) => .., None => not_a_rider }` 更短，
        // 也更难漏——新加分支时不会忘了写兜底。
        let Some(rid) = role.rider_id() else {
            let action = client_action_name(&msg);
            return self.not_a_rider(conn_id, action);
        };

        match msg {
            M::Claim {
                order_id,
                back_order,
            } => self.do_claim(conn_id, rid, order_id, back_order),
            M::Reject { order_id } => {
                let r = scheduler::reject_order(&mut self.world, rid, order_id);
                self.finish_simple(conn_id, "reject", r)
            }
            // 接受指派单只是把「待确认」标记摘掉，世界状态早在指派那一刻就定死了，
            // 所以这里不产生任何要广播的事件。
            M::AcceptAssign { order_id } => {
                let r = scheduler::accept_assign(&mut self.world, rid, order_id).map(|()| vec![]);
                self.finish_simple(conn_id, "accept_assign", r)
            }
            M::Urge { order_id } => {
                let r = scheduler::urge_order(&mut self.world, rid, order_id);
                match r {
                    Ok((success, events)) => {
                        self.publish(&events);
                        self.hub.send_ack(
                            conn_id,
                            &Ack::ok_with("urge", json!({ "success": success })),
                        );
                    }
                    Err(e) => self.ack_err(conn_id, "urge", e),
                }
            }
            // 报备：目前只有「商家出餐慢」。**报备不当场加时**，
            // 只在订单上挂个记，出餐那一刻按实际等餐时长结算
            // （见 `tick::finish_waiting` 与 `SimConfig::report`）。
            M::ReportIncident { order_id, kind } => match kind {
                IncidentKind::MerchantSlow => {
                    match scheduler::report_slow(&mut self.world, rid, order_id) {
                        Ok(events) => {
                            self.publish(&events);
                            let mult = self.world.cfg.report.slow_multiplier;
                            self.hub.send_ack(
                                conn_id,
                                &Ack::ok_with(
                                    "report_incident",
                                    json!({
                                        "kind": "merchant_slow",
                                        "slow_multiplier": mult,
                                        "note": "已记录：出餐时按实际等餐时长补承诺时限",
                                    }),
                                ),
                            );
                        }
                        Err(e) => self.ack_err(conn_id, "report_incident", e),
                    }
                }
            },
            M::ArriveShop { order_id } => {
                let r = scheduler::arrive_shop(&mut self.world, rid, order_id);
                self.finish_simple(conn_id, "arrive_shop", r)
            }
            M::ArriveCustomer { order_id } => {
                let r = scheduler::arrive_customer(&mut self.world, rid, order_id);
                self.finish_simple(conn_id, "arrive_customer", r)
            }
            M::Deliver { order_id } => {
                let r = scheduler::deliver(&mut self.world, rid, order_id);
                self.finish_simple(conn_id, "deliver", r)
            }
            M::SetOnline { online } => {
                let r = scheduler::set_online(&mut self.world, rid, online);
                self.finish_simple(conn_id, "set_online", r)
            }
            M::SetSpeedMode { mode } => {
                let r = scheduler::set_speed_mode(&mut self.world, rid, mode);
                self.finish_simple(conn_id, "set_speed_mode", r)
            }
            M::SetPosition { lat, lng } => self.do_set_position(conn_id, rid, lat, lng),
            M::ChangePassword {
                old_password,
                new_password,
            } => self.do_change_password(conn_id, rid, old_password, new_password),
            M::TaskMessage { order_id, text } => self.do_task_message(conn_id, rid, order_id, text),
            // 订单会话（末端交付沟通）：**不要求挂任务**，任何到手单都能说。
            M::ChatSay { order_id, text } => {
                self.do_chat_say(conn_id, rid, order_id, text, "chat_say")
            }
            M::ChatPreset { order_id, preset } => self.do_chat_say(
                conn_id,
                rid,
                order_id,
                preset.text().to_string(),
                "chat_preset",
            ),

            // 分流保证只有骑手动作会进到这里；其余消息不该出现。
            _ => self
                .hub
                .send_error(conn_id, code::BAD_REQUEST, "该消息不属于骑手动作"),
        }
    }

    /// 控制端指令 + 杂项（非骑手动作的消息）。
    ///
    /// 控制端分支几乎都用 [`Self::control`] 包一层——它统一检查
    /// `Role::Control`、统一发 ack、统一把闭包产生的事件塞进 `outbox`。
    /// 新增控制端指令请沿用这个包装，别手写权限判断。
    fn control_or_misc(&mut self, conn_id: ConnId, role: Role, msg: ClientMessage) {
        use ClientMessage as M;

        match msg {
            // ---------------- 杂项：任何角色都能发 ----------------
            M::Hello { .. } => self.hub.send_error(conn_id, code::BAD_REQUEST, "重复握手"),
            M::Resync => self.send_snapshot(conn_id, role),
            M::Ping => {
                let t = self.world.elapsed_min;
                self.hub
                    .send_to(conn_id, &Envelope::new("pong", json!({ "elapsed_min": t })));
            }

            // ---------------- 控制端 ----------------
            // ---------------- 控制端 ----------------
            M::SetPaused { paused } => self.control(conn_id, role, "set_paused", |app| {
                if paused {
                    if app.world.cfg.speed_multiplier != 0 {
                        app.paused_multiplier = app.world.cfg.speed_multiplier;
                    }
                    app.world.cfg.speed_multiplier = 0;
                } else if app.world.cfg.speed_multiplier == 0 {
                    app.world.cfg.speed_multiplier = app.paused_multiplier.max(1);
                }
                app.beat_reset = true;
                Some(json!({ "speed_multiplier": app.world.cfg.speed_multiplier }))
            }),
            M::SetSpeedMultiplier { multiplier } => {
                self.control(conn_id, role, "set_speed_multiplier", |app| {
                    let m = multiplier.min(60);
                    app.world.cfg.speed_multiplier = m;
                    if m > 0 {
                        // 选倍率档 = 退出实时档：两个模式互斥。
                        app.world.cfg.realtime = false;
                        app.paused_multiplier = m;
                        app.kick_humans_offline();
                    }
                    app.beat_reset = true;
                    Some(json!({
                        "speed_multiplier": m,
                        "realtime": app.world.cfg.realtime,
                        "tick_interval_ms": app.world.cfg.tick_interval_ms(),
                    }))
                })
            }
            M::SetWeather { weather } => self.control(conn_id, role, "set_weather", |app| {
                if app.world.set_weather(weather) {
                    app.discard_pending_decision("director");
                    app.outbox.push(SimEvent::WeatherChanged {
                        weather,
                        label: weather.label(),
                        speed_factor: weather.speed_factor(),
                        rain_bonus_cents: weather.rain_bonus_cents(),
                    });
                }
                Some(json!({ "weather": weather.label() }))
            }),
            M::SetCommissionRate { rate } => {
                self.control(conn_id, role, "set_commission_rate", |app| {
                    let r = rate.clamp(0.0, 0.30);
                    if app.world.cfg.commission_rate != r {
                        app.discard_pending_decision("director");
                    }
                    app.world.cfg.commission_rate = r;
                    Some(json!({ "commission_rate": r }))
                })
            }
            M::ForceAssign {
                order_id,
                rider_id,
                mode,
            } => self.control(conn_id, role, "force_assign", |app| {
                match scheduler::assign_forced(&mut app.world, order_id, rider_id, mode) {
                    Ok(assignment) => {
                        let events = app.claim_events(&assignment);
                        app.outbox.extend(events);
                        // 实际生效的方式可能被服务端纠正过（被强制下线的人只能收强制单），
                        // 回执如实说，别让控制台以为指派成功的是「可拒」的那种。
                        let actual = app
                            .world
                            .order(order_id)
                            .and_then(|o| o.assign_mode)
                            .unwrap_or(mode);
                        Some(json!({
                            "order_id": order_id,
                            "rider_id": rider_id,
                            "assign_mode": actual,
                        }))
                    }
                    Err(e) => {
                        app.outbox_err = Some(e);
                        None
                    }
                }
            }),
            M::Reassign {
                order_id,
                rider_id,
                mode,
            } => self.control(conn_id, role, "reassign", |app| {
                match scheduler::reassign(&mut app.world, order_id, rider_id, mode) {
                    Ok(out) => {
                        let events = app.reassign_events(&out);
                        app.outbox.extend(events);
                        Some(json!({
                            "order_id": order_id,
                            "from_rider_id": out.from_rider,
                            "rider_id": rider_id,
                            "assign_mode": mode,
                        }))
                    }
                    Err(e) => {
                        app.outbox_err = Some(e);
                        None
                    }
                }
            }),
            M::SetLlmEnabled { enabled } => self.control(conn_id, role, "set_llm_enabled", |app| {
                let actual = enabled && app.brain.is_enabled();
                app.opts.llm_enabled = actual;
                app.world.cfg.llm_brain_enabled = actual;
                Some(json!({ "llm_enabled": actual }))
            }),
            M::SetConfig(patch) => {
                // `control` 的错误通道只认 `ClaimError`（业务拒绝），
                // 装不下"配置非法"这种参数错误。所以在进入 control 之前
                // 先挡一道：非法值直接回 error 信封，而不是"成功但没有数据"。
                if role != Role::Control {
                    self.hub.send_ack(
                        conn_id,
                        &Ack::err("set_config", code::NOT_A_CONTROLLER, "只有控制端能改世界"),
                    );
                } else {
                    match Self::validate_patch(&patch) {
                        Err(msg) => {
                            self.hub.send_ack(
                                conn_id,
                                &Ack::err("set_config", code::BAD_REQUEST, &msg),
                            );
                        }
                        Ok(()) => self.apply_set_config(conn_id, role, patch),
                    }
                }
            }
            M::SetRiderOnline { rider_id, online } => self.control(
                conn_id,
                role,
                "set_rider_online",
                |app| match scheduler::set_online(&mut app.world, rider_id, online) {
                    Ok(events) => {
                        app.outbox.extend(events);
                        Some(json!({ "rider_id": rider_id, "online": online }))
                    }
                    Err(e) => {
                        app.outbox_err = Some(e);
                        None
                    }
                },
            ),
            M::SetRealtime {
                enabled,
                wall_minute,
                tz_offset_min,
            } => self.control(conn_id, role, "set_realtime", |app| {
                if let Some(off) = tz_offset_min {
                    // 合法范围 UTC-12 ~ UTC+14；越界只可能是客户端算错了，
                    // 夹住比拒掉好——拒掉会让实时档整个不可用。
                    app.clock_offset_min = Some(off.clamp(-12 * 60, 14 * 60));
                }
                app.world.cfg.realtime = enabled;
                if !enabled {
                    // 退回模拟档：真人不能留在加速世界里。
                    app.kick_humans_offline();
                }
                let mut aligned = None;
                if enabled {
                    // 有时区偏移就以本机墙钟为准（此后每秒对表）；
                    // 没有就退回客户端给的分钟数，服务端不引时区库。
                    aligned = match app.apply_wall_clock() {
                        Some(m) => Some(m),
                        None => {
                            let minute = wall_minute.unwrap_or_else(utc_minute_of_day);
                            Some(app.world.align_clock(minute))
                        }
                    };
                }
                // 对齐完要从「现在」重新计时：否则上一档剩下的那半个节拍
                // 会立刻把刚对齐的钟面推走一分钟。
                app.beat_reset = true;
                // 实时档 60 秒才一个 tick，不补这一帧控制台的时钟会「卡住」。
                app.outbox.push(SimEvent::Tick {
                    day: app.world.day,
                    sim_minute: app.world.sim_minute,
                    elapsed_min: app.world.elapsed_min,
                    speed_multiplier: app.world.cfg.speed_multiplier,
                });
                Some(json!({
                    "realtime": enabled,
                    "wall_minute": aligned,
                    "sim_minute": app.world.sim_minute,
                    "tz_offset_min": app.clock_offset_min,
                    "tick_interval_ms": app.world.cfg.tick_interval_ms(),
                }))
            }),
            // 停服务：**先回执再停机**。反过来的话控制台只会看到连接被切断，
            // 分不清是"点上了"还是"服务本来就挂了"。
            M::StopServer => {
                if role != Role::Control {
                    self.hub.send_ack(
                        conn_id,
                        &Ack::err("stop_server", code::NOT_A_CONTROLLER, "只有控制端能改世界"),
                    );
                    return;
                }
                self.hub.send_ack(
                    conn_id,
                    &Ack::ok_with("stop_server", json!({ "stopping": true })),
                );
                match &self.stop_tx {
                    Some(tx) => {
                        let _ = tx.send(true);
                    }
                    // 没起监听（测试里直接跑主循环）：回执照给，只是没有可停的东西。
                    None => tracing::warn!("收到 stop_server，但当前没起服务，忽略"),
                }
            }
            M::RenameRider { rider_id, name } => match self.account_rename_plan(rider_id, &name) {
                Err(reason) => {
                    self.ack_fail(conn_id, "rename_rider", code::BAD_CREDENTIALS, &reason)
                }
                Ok(account_move) => {
                    self.control(conn_id, role, "rename_rider", move |app| {
                        let changed = app.world.rename_rider(rider_id, &name);
                        if changed {
                            // 账号名是主键，改了名就得跟着搬，否则旧名字还能登进一具新身体
                            if let Some((from, to)) = &account_move
                                && let Err(e) = app.store.rename_account(from, to)
                            {
                                // 重名在前面已经拦过，走到这儿只可能是库出了问题
                                tracing::warn!(%from, %to, "账号改名没落库：{e}");
                            }
                            if let Some(ev) = scheduler::state_event(&app.world, rider_id) {
                                app.outbox.push(ev);
                            }
                            app.persist_rider_names();
                        }
                        Some(json!({ "changed": changed, "rider_id": rider_id }))
                    })
                }
            },
            M::SetRiderNames { names } => self.control(conn_id, role, "set_rider_names", |app| {
                let changed = app.world.apply_rider_names(&names);
                for id in &changed {
                    if let Some(ev) = scheduler::state_event(&app.world, *id) {
                        app.outbox.push(ev);
                    }
                }
                app.persist_rider_names();
                Some(json!({
                    "changed": changed.len(),
                    "names": app.world.sim_rider_names(),
                }))
            }),
            M::SetLlmConfig {
                api_key,
                base_url,
                model,
                layer_models,
            } => self.control(conn_id, role, "set_llm_config", |app| {
                app.apply_llm_config(api_key, base_url, model, layer_models);
                // 配完立刻把新的「配没配 / 什么模型」推给控制端，表单才能回显。
                app.push_server_info();
                Some(json!({
                    "llm_configured": app.llm_config.has_key(),
                    "base_url": app.llm_config.base_url,
                    "model": app.llm_config.model,
                    "models": app.layer_models.to_json(),
                }))
            }),
            M::ListModels => self.control(conn_id, role, "list_models", |app| {
                // 真去问上游，但走后台任务：网络慢不能把世界卡住。
                app.spawn_list_models(conn_id);
                Some(json!({ "pending": true }))
            }),
            M::AiQuery => self.control(conn_id, role, "ai_query", |app| {
                let state = app.ai_state();
                app.push_ai_state();
                Some(state)
            }),
            M::SetAi(patch) => self.control(conn_id, role, "set_ai", |app| {
                let out = match app.rpc_set_ai(&patch) {
                    Ok(v) => v,
                    Err(e) => return Some(json!({ "ok": false, "message": e.message })),
                };
                app.push_ai_state();
                Some(out)
            }),
            M::RejectAi { decision_id } => self.control(conn_id, role, "reject_ai", |app| {
                let out = app
                    .rpc_reject_ai(decision_id)
                    .unwrap_or_else(|e| json!({ "ok": false, "message": e.message }));
                // 撤完立刻让控制端看到「还能撤什么」变了。
                app.push_ai_state();
                Some(out)
            }),
            // 临时插单：控制台地图上点两个点就能造一张单。
            M::CreateOrder {
                merchant_name,
                merchant_lat,
                merchant_lng,
                customer_name,
                customer_address,
                customer_lat,
                customer_lng,
                fee_cents,
                prep_seconds,
            } => {
                if !valid_latlng(merchant_lat, merchant_lng)
                    || !valid_latlng(customer_lat, customer_lng)
                {
                    self.ack_fail(
                        conn_id,
                        "create_order",
                        code::BAD_REQUEST,
                        "两端坐标都得是有效经纬度",
                    );
                } else {
                    self.control(conn_id, role, "create_order", |app| {
                        // 控制台给的是**当前下发坐标系**下的坐标，世界内部一律 GCJ-02。
                        // 换算只在这一处入口发生，不让它渗进业务层。
                        let cs = app.world.cfg.coord_system;
                        let m = from_coord_system(LatLng::new(merchant_lat, merchant_lng), cs);
                        let c = from_coord_system(LatLng::new(customer_lat, customer_lng), cs);
                        let id = app.world.create_custom_order(CustomOrderSpec {
                            merchant_name,
                            merchant_lat: m.lat,
                            merchant_lng: m.lng,
                            customer_name,
                            customer_address,
                            customer_lat: c.lat,
                            customer_lng: c.lng,
                            fee_cents,
                            // 控制台没填就是 30 秒：真人骑手的默认出餐节奏。
                            prep_seconds: Some(prep_seconds.unwrap_or(30)),
                        });
                        // 不等下一拍 tick：控制台点完「创建」就该在大厅看见它。
                        if let Some(order) = app.world.order(id) {
                            let window_ms = app.world.cfg.claim_window_secs as u64 * 1000;
                            app.outbox.push(SimEvent::OrderBroadcast {
                                order: Box::new(order.clone()),
                                window_ms,
                                expires_in_ms: window_ms,
                            });
                        }
                        Some(json!({ "order_id": id }))
                    })
                }
            }
            // 清空钱包：纯测试辅助，**不给任何业务校验**——二次确认在控制台那侧。
            M::ResetRiderWallet { rider_id } => {
                self.control(conn_id, role, "reset_rider_wallet", |app| {
                    let Some(rider) = app.world.rider_mut(rider_id) else {
                        app.outbox_err = Some(ClaimError::RiderNotFound);
                        return None;
                    };
                    let cleared = economy::reset_wallet(rider);
                    if let Some(ev) = scheduler::state_event(&app.world, rider_id) {
                        app.outbox.push(ev);
                    }
                    Some(json!({ "rider_id": rider_id, "cleared_cents": cleared }))
                })
            }

            // 骑手动作理论上已被 `on_client` 的分流拦走；走到这里说明
            // `on_client` 的分流表和这个 match 不同步。报明确错误，
            // 好过静默吞掉——同步漏了要立刻发现，而不是等到功能失灵。
            _ => self
                .hub
                .send_error(conn_id, code::BAD_REQUEST, "该消息不属于控制端指令"),
        }
    }

    /// 把三层 AI 状态推给控制端（`ai_state` 是一条**控制端专用**事件）。
    fn push_ai_state(&mut self) {
        let state = self.ai_state();
        self.hub.send_to_control(&Envelope::new("ai_state", state));
    }

    /// 应用控制台提交的 LLM 配置：改配置 → 重建 brain/judge → 落库。
    ///
    /// `None` = 这一项不动；`api_key` 传空串 = 清除 Key（连带把大脑开关落下）。
    /// Key 只进数据库，不下发、不写日志。
    ///
    /// `layer_models` 只覆盖传进来的那几层，值传空串 = 该层回退到全局模型。
    fn apply_llm_config(
        &mut self,
        api_key: Option<String>,
        base_url: Option<String>,
        model: Option<String>,
        layer_models: Option<std::collections::BTreeMap<String, String>>,
    ) {
        self.cancel_request(None, "llm_config_changed");
        self.discard_pending_decision("rider");
        self.discard_pending_decision("director");
        if let Some(k) = api_key {
            self.llm_config.api_key = k.trim().to_string();
        }
        if let Some(u) = base_url {
            let u = u.trim();
            self.llm_config.base_url = if u.is_empty() {
                LlmConfig::default().base_url
            } else {
                // 控制台里最容易把完整端点（…/v1/chat）当根路径填进来，
                // 归一化一次，省得下游拼出 `/v1/chat/models` 这种 404。
                crate::llm::normalize_base_url(u)
            };
        }
        if let Some(m) = model {
            let m = m.trim();
            self.llm_config.model = if m.is_empty() {
                LlmConfig::default().model
            } else {
                m.to_string()
            };
        }
        if let Some(map) = layer_models {
            for (key, value) in map {
                // `LayerModels::set` 会把空串当 None —— 正好是「这层回退全局」。
                match LayerKey::from_key(key.trim()) {
                    Some(layer) => self.layer_models.set(layer, Some(value)),
                    // 认不出来的层名直接忽略：控制台名字改了不至于把整份配置打回去。
                    None => tracing::warn!(key = %key, "分层模型：认不出的层名，已忽略"),
                }
            }
        }

        // 重建客户端：三层大脑与任务判定共用同一份配置，按层挑模型。
        self.brain = TacticalBrain::from_config(
            &self
                .llm_config
                .for_layer(&self.layer_models, LayerKey::Rider),
        );
        self.judge = TaskJudge::from_config(&self.llm_config);
        self.director = DirectorBrain::from_config(
            &self
                .llm_config
                .for_layer(&self.layer_models, LayerKey::Director),
        );
        self.orchestrator = AiOrchestrator::from_config(&self.llm_config);
        // 站长的指令搭骑手层那一轮下发，不单独占坑。
        self.orchestrator.set_layer_enabled(AiLayer::Station, false);
        // 换了 Key / 模型，旧的间隔记录与操作史不再适用。
        self.world_history.clear();

        let has_key = self.llm_config.has_key();
        self.opts.llm_enabled = has_key;
        if !has_key {
            // 没 Key 就没有 LLM 可言，开关一并落下，
            // 免得 UI 显示「已开启」却毫无反应。
            self.world.cfg.llm_brain_enabled = false;
        }
        self.persist_llm_config();
    }

    /// 把当前 LLM 配置落库。Key 明文入库——本地模拟器，不上 vault。
    fn persist_llm_config(&self) {
        let _ = self.store.set_meta("llm_api_key", &self.llm_config.api_key);
        let _ = self
            .store
            .set_meta("llm_base_url", &self.llm_config.base_url);
        let _ = self.store.set_meta("llm_model", &self.llm_config.model);
        // 分层模型也要落库，否则控制台选好的模型一重启就回退。
        if let Ok(json) = serde_json::to_string(&self.layer_models.to_json()) {
            let _ = self.store.set_meta("llm_layer_models", &json);
        }
    }

    /// 后台去问上游有哪些模型，结果从 `models_tx` 回到主循环。
    ///
    /// **不在主循环里 await**：上游慢（或不通）时世界照跑。
    fn spawn_list_models(&mut self, conn_id: ConnId) {
        let cfg = self.llm_config.clone();
        let tx = self.models_tx.clone();
        tokio::spawn(async move {
            let outcome = match LlmClient::metadata_only(cfg) {
                Ok(client) => client.list_models().await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(ModelListing { conn_id, outcome });
        });
    }

    /// 把模型清单（或失败原因）回给点名要它的那条连接。
    fn on_models(&mut self, listing: ModelListing) {
        let payload = match listing.outcome {
            Ok(models) => json!({
                "ok": true,
                "count": models.len(),
                "models": models,
                // 顺带把「现在三层各用什么」带回去，下拉框可以直接回显。
                "current": {
                    "global": self.llm_config.model,
                    "layers": self.layer_models.to_json(),
                },
            }),
            Err(message) => json!({
                "ok": false,
                "count": 0,
                "models": [],
                "message": message,
            }),
        };
        self.hub
            .send_to(listing.conn_id, &Envelope::new("ai_models", payload));
    }

    /// 把当前模拟骑手名单落库，重启后接着用。
    fn persist_rider_names(&self) {
        if let Ok(t) = serde_json::to_string(&self.world.sim_rider_names()) {
            let _ = self.store.set_meta("rider_names", &t);
        }
    }

    /// 应用 `set_config`，返回状态被连带改动的骑手。
    ///
    /// 返回 `Err` 表示**整条补丁一条都没落地**——先校验、后应用，
    /// 不做"能落的先落"。半套配置生效比整条报错更难排查：
    /// 管理员看到报错了，却不知道哪些字段其实已经改了。
    fn apply_config_patch(&mut self, p: &crate::net::ConfigPatch) -> Result<Vec<RiderId>, String> {
        // 派单半径是唯一严格校验的字段：它决定"骑手能看见哪些单"，
        // 越界静默夹取会让人以为设成 0 生效了。老字段保持原有的 clamp 行为，
        // 不在这里顺手改——那会连带改变既有测试与控制台的预期。
        if let Some(v) = p.dispatch_radius_km {
            crate::sim::dispatch::validate_radius_km(v)?;
        }
        // 推荐概率同样是"参数错误必须报出来"的字段：
        // 百分比写错（比如想填 20 却填了 200）静默夹到 100 会让人以为生效了。
        if let Some(v) = p.recommend_percent
            && v > 100
        {
            return Err(format!("推荐概率需在 0~100 之间，收到 {v}"));
        }
        // 压单时长：越界同样报错。0 = 关闭，60 是上限（再长就成了囤单，
        // 单子会在进大厅前先超时）。
        if let Some(v) = p.hold_minutes
            && v > crate::sim::config::HOLD_MINUTES_MAX
        {
            return Err(format!(
                "压单时长需在 0~{} 分钟之间，收到 {v}",
                crate::sim::config::HOLD_MINUTES_MAX
            ));
        }

        let cfg = &mut self.world.cfg;
        if let Some(v) = p.dispatch_radius_km {
            cfg.dispatch_radius_km = v;
        }
        if let Some(v) = p.recommend_percent {
            cfg.recommend_percent = v;
        }
        if let Some(v) = p.hold_minutes {
            cfg.hold_minutes = v;
        }
        if let Some(v) = p.claim_window_secs {
            cfg.claim_window_secs = v.clamp(1, 10);
        }
        if let Some(v) = p.allow_speeding {
            cfg.allow_speeding = v;
        }
        if let Some(v) = p.allow_unrestricted {
            cfg.allow_unrestricted = v;
        }
        // 只影响真人当下的操作能不能生效，不需要回滚任何骑手状态。
        if let Some(v) = p.allow_rider_violation {
            cfg.allow_rider_violation = v;
        }
        // 半径同理：只影响之后的点到店 / 送达判定。
        if let Some(v) = p.arrive_radius_m {
            cfg.arrive_radius_m = v.min(2000);
        }
        if let Some(v) = p.backorder_enabled {
            cfg.backorder_enabled = v;
        }
        if let Some(v) = p.backorder_max {
            cfg.backorder.max_held = v.clamp(1, 5);
        }
        if let Some(v) = p.discriminative_commission {
            cfg.discriminative_commission = v;
        }
        if let Some(v) = p.show_expected_value {
            cfg.show_expected_value = v;
        }
        if let Some(v) = p.ai_batch_enabled {
            cfg.ai_batch_enabled = v;
        }
        if let Some(v) = p.max_orders_per_day {
            cfg.max_orders_per_day = v;
        }
        // 改上限**不回滚**已用掉的额度：拒单次数是当天既成事实，
        // 调低上限只会让「额度已满」更早出现，不会把已拒的还回去。
        if let Some(v) = p.max_rejects_per_day {
            cfg.max_rejects_per_day = v.min(999);
        }
        // 只影响下发时的坐标转换，世界状态不动。
        if let Some(v) = p.coord_system {
            cfg.coord_system = v;
        }
        // 合并单 / 凑单：只影响之后的派单与出单，已经在跑的单不动。
        if let Some(v) = p.merge_max_per_rider {
            cfg.merge.algorithm_max_per_rider = v.clamp(1, 3);
        }
        if let Some(v) = p.merge_merchant_cap {
            cfg.merge.max_active_orders_per_merchant = v.min(6);
        }
        if let Some(v) = p.merge_wait_min {
            cfg.merge.wait_for_merge_min = v.min(10);
        }
        // 事故：只影响之后掷的骰子，已经躺在医院里的那单不动。
        if let Some(v) = p.accident_enabled {
            cfg.accident.enabled = v;
        }
        if let Some(v) = p.accident_rate_multiplier {
            cfg.accident.rate_multiplier = v.clamp(0.0, 3.0);
        }
        // 情绪：关掉只是不再涨落，骑手当下的情绪值保留（下次日结回满）。
        if let Some(v) = p.mood_enabled {
            cfg.mood.enabled = v;
        }
        if let Some(v) = p.mood_lazy_threshold_max {
            cfg.mood.lazy_threshold_max = v.clamp(1.0, 2.0);
        }
        if let Some(v) = p.report_slow_multiplier {
            let (lo, hi) = crate::sim::config::REPORT_SLOW_MULTIPLIER_RANGE;
            cfg.report.slow_multiplier = v.clamp(lo, hi);
        }
        // 计价规则只影响之后新生成的订单，已在跑的单沿用当时的报价。
        if let Some(v) = p.base_fee_cents {
            cfg.fee.base_fee_cents = v.clamp(0, 2_000);
        }
        if let Some(v) = p.per_km_over_cents {
            cfg.fee.per_km_over_cents = v.clamp(0, 1_000);
        }
        if let Some(v) = p.level_bonus_per_level_cents {
            cfg.fee.level_bonus_per_level_cents = v.clamp(0, 500);
        }

        let mut changed = self.world.enforce_speed_policy();
        if let Some(n) = p.sim_rider_count {
            changed.extend(self.world.set_sim_rider_count(n));
        }
        changed.sort_unstable();
        changed.dedup();
        if p.ai_batch_enabled == Some(false) {
            self.cancel_request(Some(AiLayer::Rider), "batch_dispatch_disabled");
            self.discard_pending_decision("rider");
        }
        Ok(changed)
    }

    /// 握手。
    fn do_hello(
        &mut self,
        conn_id: ConnId,
        token: Option<String>,
        rider_name: Option<String>,
        password: Option<String>,
        proto: Option<String>,
    ) {
        if let Some(v) = proto.as_deref()
            && v != PROTOCOL_VERSION
        {
            self.hub.send_error(
                conn_id,
                code::PROTOCOL_MISMATCH,
                &format!("服务端协议 {PROTOCOL_VERSION}，客户端 {v}"),
            );
            self.hub.unregister(conn_id);
            return;
        }

        // 正门：骑手名 + 密码。给了名字就**不再看令牌**——两者同时生效会出现
        // 「密码是对的，但令牌把人绑到了另一个骑手」这种说不清、也查不出的状态。
        let (role, name) = if let Some(raw) = rider_name.as_deref() {
            match self.login_with_password(raw, password.as_deref().unwrap_or_default()) {
                Ok(v) => v,
                Err((c, msg)) => {
                    self.hub.send_error(conn_id, c, &msg);
                    self.hub.unregister(conn_id);
                    return;
                }
            }
        } else {
            match token.as_deref() {
                None => {
                    if self.opts.allow_control {
                        (Role::Control, "控制端".to_string())
                    } else {
                        (Role::Spectator, "观战".to_string())
                    }
                }
                Some(t) => match parse_token(t) {
                    Some(Token::Control(secret)) => match self.opts.control_token.as_deref() {
                        Some(expected) if !expected.is_empty() && expected == secret => {
                            (Role::Control, "控制端".to_string())
                        }
                        _ => {
                            self.hub
                                .send_error(conn_id, code::UNAUTHORIZED, "控制端令牌无效");
                            self.hub.unregister(conn_id);
                            return;
                        }
                    },
                    Some(Token::Rider(id)) => match self.world.rider(id) {
                        Some(r) => (Role::Rider(id), r.name.clone()),
                        None => {
                            self.hub.send_error(
                                conn_id,
                                code::UNAUTHORIZED,
                                &format!("骑手 {} 不存在", crate::sim::rider_key(id)),
                            );
                            self.hub.unregister(conn_id);
                            return;
                        }
                    },
                    Some(Token::New(nick)) => {
                        let nick = nick.trim();
                        let nick = if nick.is_empty() { "新骑手" } else { nick };
                        let id = self.world.spawn_human_rider(nick);
                        let name = self
                            .world
                            .rider(id)
                            .map(|r| r.name.clone())
                            .unwrap_or_else(|| nick.to_string());
                        tracing::info!(rider_id = id, %name, "新骑手接入");
                        (Role::Rider(id), name)
                    }
                    None => {
                        self.hub
                            .send_error(conn_id, code::UNAUTHORIZED, "无法识别的令牌");
                        self.hub.unregister(conn_id);
                        return;
                    }
                },
            }
        };

        self.hub.set_role(conn_id, role, name);
        self.hub.mark_ready(conn_id);

        let mut events = Vec::new();
        if let Role::Rider(id) = role {
            // 骑手连上来就是想跑单。手上有单时 set_online 会失败，忽略即可。
            if let Ok(evs) = scheduler::set_online(&mut self.world, id, true) {
                events = evs;
            }
        }

        let snapshot = render_snapshot(&self.world, role, self.world.elapsed_min);
        let welcome = crate::net::Welcome {
            protocol_version: PROTOCOL_VERSION,
            role: role.as_str(),
            rider_id: role.rider_id(),
            rider_key: role.rider_id().map(crate::sim::rider_key),
            tick_interval_ms: self.world.cfg.tick_interval_ms(),
            server_minute: self.world.sim_minute,
            snapshot,
        };
        let value = serde_json::to_value(&welcome).unwrap_or(serde_json::Value::Null);
        self.hub.send_to(conn_id, &Envelope::new("welcome", value));

        if !events.is_empty() {
            self.publish(&events);
        }
        self.push_server_info();
    }

    /// 名字 + 密码登录（烽火台建的号）。
    ///
    /// 失败给的是**协议错误码 + 一句给骑手看的话**：「密码不对」和「还没建号」
    /// 必须分得开，否则骑手会一直重试密码，而其实该去找管理端要二维码。
    fn login_with_password(
        &mut self,
        raw_name: &str,
        password: &str,
    ) -> Result<(Role, String), (&'static str, String)> {
        let Some(name) = crate::auth::normalize_name(raw_name) else {
            return Err((code::BAD_CREDENTIALS, "骑手名字不能是空的".into()));
        };

        // 查库失败按「没有这个号」处理——登录这条路宁可拒绝也不放行。
        // 库真挂了会在启动日志里有 warn，不会没人知道。
        let Some(stored) = self.store.account_hash(&name).unwrap_or(None) else {
            return Err((
                code::NO_ACCOUNT,
                format!("「{name}」还没建号，去烽火台要一张二维码"),
            ));
        };
        if !crate::auth::verify_password(&stored, password) {
            return Err((code::UNAUTHORIZED, "密码不对".into()));
        }

        // 复用世界里的同名身体：账号是长期身份，骑手只是这一局里的一具身体。
        // 服务端一重启身体就没了、账号还在，所以找不到就现建一具——这也是
        // 「重启后老账号还能登」的全部实现。
        let id = match self.world.human_rider_named(&name) {
            Some(id) => id,
            None => {
                let id = self.world.spawn_human_rider(&name);
                tracing::info!(rider_id = id, %name, "账号登录：这个号在本局还没有身体，建一具");
                id
            }
        };
        Ok((Role::Rider(id), name))
    }

    /// 骑手改自己的密码。**旧密码必须对**——连上了不等于能改这个号，
    /// 否则捡到一台没锁屏的手机就能把号改走。
    fn do_change_password(
        &mut self,
        conn_id: ConnId,
        rid: RiderId,
        old_password: String,
        new_password: String,
    ) {
        let Some(name) = self.world.rider(rid).map(|r| r.name.clone()) else {
            return self.ack_fail(conn_id, "change_password", code::UNAUTHORIZED, "骑手不存在");
        };
        if let Err(why) = crate::auth::check_password(&new_password) {
            return self.ack_fail(conn_id, "change_password", code::BAD_CREDENTIALS, &why);
        }
        let Some(stored) = self.store.account_hash(&name).unwrap_or(None) else {
            return self.ack_fail(
                conn_id,
                "change_password",
                code::NO_ACCOUNT,
                "这个骑手没有账号，改密码得先让烽火台建号",
            );
        };
        if !crate::auth::verify_password(&stored, &old_password) {
            return self.ack_fail(conn_id, "change_password", code::UNAUTHORIZED, "旧密码不对");
        }

        let result = crate::auth::hash_password(&new_password).and_then(|h| {
            self.store
                .set_account_password(&name, &h)
                .map_err(|e| e.to_string())
        });
        match result {
            Ok(()) => {
                tracing::info!(%name, "骑手改了自己的密码");
                self.hub.send_ack(conn_id, &Ack::ok("change_password"));
            }
            Err(e) => self.ack_fail(conn_id, "change_password", code::INTERNAL, &e),
        }
    }

    /// 真人骑手改名时账号要不要跟着搬。
    ///
    /// - `Ok(None)` → 不用搬：模拟骑手，或者这位真人骑手还没有账号。
    /// - `Ok(Some((from, to)))` → 得把账号从 `from` 搬到 `to`。
    /// - `Err` → **整个改名都不要做**。目标是别人已有的账号名时，世界改了名字、
    ///   账号却没搬，等于把那个账号的登录指向了一具陌生的身体。
    fn account_rename_plan(
        &self,
        rider_id: RiderId,
        new_name: &str,
    ) -> Result<Option<(String, String)>, String> {
        let Some(rider) = self.world.rider(rider_id) else {
            return Ok(None);
        };
        if rider.kind != RiderKind::Human {
            return Ok(None);
        }
        let old = rider.name.clone();
        // 名字不合法世界那边自己会拒，这里不用重复报错
        let Some(new) = World::sanitize_rider_name(new_name) else {
            return Ok(None);
        };
        if old == new {
            return Ok(None);
        }
        if self.store.account(&new).unwrap_or(None).is_some() {
            return Err(format!("「{new}」已经是某个骑手的账号名了，换一个"));
        }
        Ok(if self.store.account(&old).unwrap_or(None).is_some() {
            Some((old, new))
        } else {
            None
        })
    }

    fn send_snapshot(&mut self, conn_id: ConnId, role: Role) {
        let snap = render_snapshot(&self.world, role, self.world.elapsed_min);
        self.hub.send_to(conn_id, &Envelope::new("snapshot", snap));
    }
}

/// `hello.token` 的解析结果。
#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    /// 绑定到已存在的骑手。
    Rider(RiderId),
    /// 现场创建一个真人骑手，`&str` 是昵称。
    New(&'a str),
    /// 控制端，`&str` 要与 `RIDER_SIM_CONTROL_TOKEN` 一致。
    Control(&'a str),
}

/// 解析令牌。接受 `rider:3` / `r7` / `new:张师傅` / `control:<令牌>`。
fn parse_token(raw: &str) -> Option<Token<'_>> {
    let t = raw.trim();
    if let Some(secret) = t.strip_prefix("control:") {
        return Some(Token::Control(secret));
    }
    if let Some(nick) = t.strip_prefix("new:") {
        return Some(Token::New(nick));
    }
    let num = t
        .strip_prefix("rider:")
        .unwrap_or(t)
        .strip_prefix('r')
        .unwrap_or_else(|| t.strip_prefix("rider:").unwrap_or(t));
    num.parse::<RiderId>().ok().map(Token::Rider)
}

/// 给 `ClaimError` 找一个协议错误码。**`scheduler` 是唯一权威。**
fn claim_code(e: &ClaimError) -> &'static str {
    e.code()
}

/// 经纬度是否落在合法范围。控制台地图选点偶尔会漏传字段（默认 0.0），
/// 而 `(0, 0)` 是几内亚湾——真让它进世界会算出一张飞越大洋的单。
fn valid_latlng(lat: f64, lng: f64) -> bool {
    lat.is_finite()
        && lng.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lng)
        // (0, 0) 本身就是合法坐标，但它同时是「字段漏传」的缺省值，
        // 在这个界面里只可能是误操作，直接当非法处理。
        && !(lat == 0.0 && lng == 0.0)
}

/// 校验烽火台填进来的「手机该连哪儿」。
///
/// 两种写法都收：
/// - 完整 URL（`https://xxx.trycloudflare.com`、`wss://域名/rider/ws`）——
///   Cloudflared / 反代只能这么写，协议与端口不能靠猜；
/// - `主机` 或 `主机:端口`——局域网那条老路，8080 由服务端补。
///
/// 带协议时统一交给 [`crate::net::join::normalize_public_url`] 判（它就是
/// 实际拼二维码用的那套规则）；不带协议时这里只挡住明显写坏的输入。
fn validate_join_addr(raw: &str, port: u16) -> Result<(), String> {
    if raw.contains("://") {
        return crate::net::join::normalize_public_url(raw, port)
            .map(|_| ())
            .ok_or_else(|| {
                "地址不完整：写全 https://域名（反代后面只能用它）或 主机:端口".to_string()
            });
    }
    if raw.contains(|c: char| c.is_whitespace() || c == '/' || c == '?' || c == '#') {
        return Err("地址里不能有空格或路径；要挂子路径请写完整 URL（https://域名/路径）".into());
    }
    if raw.matches(':').count() > 1 {
        // IPv6 字面量（`[::1]:8080`）不在支持范围内——二维码里给的地址是
        // 「局域网 IPv4 或域名」，真要上 IPv6 得连方括号一起重新想。
        return Err("只支持 主机 或 主机:端口；IPv6 地址不在支持范围内".into());
    }
    if let Some((_, p)) = raw.rsplit_once(':')
        && p.parse::<u16>().is_err()
    {
        return Err(format!("端口「{p}」不是数字：写成 域名:端口"));
    }
    let (host, _) = crate::net::join::authority_host_port(raw, port)
        .ok_or_else(|| "地址不能是空的".to_string())?;
    if host == "0.0.0.0" {
        return Err("0.0.0.0 只对本机有意义，手机连不上；填局域网 IP 或域名".into());
    }
    Ok(())
}

/// 控制端指令的执行结果占位。`control` 用它区分「成功」和「业务失败」。
impl App {
    fn not_a_rider(&mut self, conn_id: ConnId, action: &str) {
        self.hub.send_ack(
            conn_id,
            &Ack::err(action, code::NOT_A_RIDER, "这个连接没有绑定骑手"),
        );
    }

    fn ack_err(&mut self, conn_id: ConnId, action: &str, e: ClaimError) {
        self.hub
            .send_ack(conn_id, &Ack::err(action, claim_code(&e), e.message()));
    }

    /// 给一条「协议错误码 + 中文原因」的 ack。给不来自 [`ClaimError`] 的失败用
    /// （账号、密码这类）。
    fn ack_fail(&mut self, conn_id: ConnId, action: &str, code: &'static str, msg: &str) {
        self.hub.send_ack(conn_id, &Ack::err(action, code, msg));
    }

    /// 账号表写库失败。**只有这里会 500**——账号是管理动作，失败必须让烽火台
    /// 看见，不能像模拟数据那样悄悄咽掉。
    fn db_error(action: &str, e: impl std::fmt::Display) -> ApiError {
        tracing::warn!(action, "账号表写库失败：{e}");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL,
            format!("{action}失败：{e}"),
        )
    }

    /// 处理 `Result<Vec<SimEvent>, ClaimError>`：成功就广播 + ack。
    fn finish_simple(
        &mut self,
        conn_id: ConnId,
        action: &str,
        r: Result<Vec<SimEvent>, ClaimError>,
    ) {
        match r {
            Ok(events) => {
                self.publish(&events);
                self.hub.send_ack(conn_id, &Ack::ok(action));
            }
            Err(e) => self.ack_err(conn_id, action, e),
        }
    }

    // -----------------------------------------------------------------
    // 抢单
    // -----------------------------------------------------------------

    fn do_claim(&mut self, conn_id: ConnId, rid: RiderId, order_id: OrderId, back_order: bool) {
        let result = if back_order {
            scheduler::claim_extra(&mut self.world, order_id, rid)
                .map(|(assignment, bonus)| (assignment, Some(bonus)))
        } else {
            scheduler::try_claim(&mut self.world, order_id, rid).map(|a| (a, None))
        };

        match result {
            Ok((assignment, bonus)) => {
                let events = self.claim_events(&assignment);
                self.publish(&events);
                let takehome = self
                    .world
                    .order(order_id)
                    .map(|o| o.fee.takehome_cents)
                    .unwrap_or(0);
                self.hub.send_ack(
                    conn_id,
                    &Ack::ok_with(
                        "claim",
                        json!({
                            "order_id": order_id,
                            "rider_id": rid,
                            "takehome_cents": takehome,
                            "planned_minutes": assignment.plan.total_min(),
                            "reason": assignment.reason,
                            "back_order_bonus_cents": bonus,
                        }),
                    ),
                );
            }
            // 失败也要带上 order_id：骑手可能同时滑了多张卡，只回 code 的话
            // 客户端没法把原因挂到正确的卡片上（并发抢单时尤其明显）。
            Err(e) => self.hub.send_ack(
                conn_id,
                &Ack::err_with(
                    "claim",
                    claim_code(&e),
                    e.message(),
                    json!({ "order_id": order_id }),
                ),
            ),
        }
    }

    /// 抢单成功要广播的事件：谁抢到了 + 该骑手的新状态。
    fn claim_events(&self, assignment: &crate::sim::ai::Assignment) -> Vec<SimEvent> {
        let mut events = Vec::new();
        let rider_name = self
            .world
            .rider(assignment.rider)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        let (quoted, forced, assign_mode) = self
            .world
            .order(assignment.order)
            .map(|o| (o.quoted_fee_cents(), o.forced, o.assign_mode))
            .unwrap_or((0, false, None));
        events.push(SimEvent::OrderClaimed {
            order_id: assignment.order,
            rider_id: assignment.rider,
            rider_name,
            quoted_fee_cents: quoted,
            forced,
            assign_mode,
        });
        if let Some(ev) = scheduler::state_event(&self.world, assignment.rider) {
            events.push(ev);
        }
        events
    }

    /// 改派的副作用事件：一条改派 + **两位**当事人的状态。
    ///
    /// 原骑手的状态事件不能漏：骑手卡片靠 `rider_state_changed` 刷新，
    /// 漏了他手上会一直挂着那张已经不在的单，控制端就会继续以为这单有人管。
    fn reassign_events(&self, out: &scheduler::ReassignOutcome) -> Vec<SimEvent> {
        let to_rider = out.assignment.rider;
        let to_rider_name = self
            .world
            .rider(to_rider)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        let mut events = vec![SimEvent::OrderReassigned {
            order_id: out.assignment.order,
            from_rider_id: out.from_rider,
            from_rider_name: out.from_rider_name.clone(),
            to_rider_id: to_rider,
            to_rider_name,
            phase: out.phase,
        }];
        for id in [out.from_rider, to_rider] {
            if let Some(ev) = scheduler::state_event(&self.world, id) {
                events.push(ev);
            }
        }
        events
    }

    // -----------------------------------------------------------------
    // 控制端
    // -----------------------------------------------------------------

    /// 控制端指令的统一入口。
    ///
    /// **权限检查在这里，不在 `net`。** `net` 只知道「谁连上来了」，
    /// 不知道「谁能改世界」。
    fn control<F>(&mut self, conn_id: ConnId, role: Role, action: &str, f: F)
    where
        F: FnOnce(&mut App) -> Option<serde_json::Value>,
    {
        if role != Role::Control {
            self.hub.send_ack(
                conn_id,
                &Ack::err(action, code::NOT_A_CONTROLLER, "只有控制端能改世界"),
            );
            return;
        }

        self.outbox.clear();
        self.outbox_err = None;
        let data = f(self);
        let events = std::mem::take(&mut self.outbox);
        let err = self.outbox_err.take();

        if !events.is_empty() {
            self.publish(&events);
        }
        if let Some(e) = err {
            return self.ack_err(conn_id, action, e);
        }

        // 配置类改动要让所有客户端知道，否则 UI 上的倍率/天气会停在旧值。
        self.broadcast_config_changed();

        match data {
            Some(v) => self.hub.send_ack(conn_id, &Ack::ok_with(action, v)),
            None => self.hub.send_ack(conn_id, &Ack::ok(action)),
        }
    }

    fn broadcast_config_changed(&mut self) {
        let ev = SimEvent::ConfigChanged {
            speed_multiplier: self.world.cfg.speed_multiplier,
            commission_rate: self.world.cfg.commission_rate,
            weather: self.world.weather,
        };
        self.publish(&[ev]);
    }

    // -----------------------------------------------------------------
    // 订单会话（末端交付沟通）
    // -----------------------------------------------------------------

    /// 骑手在订单会话里说一句话。
    ///
    /// 与 [`App::do_task_message`] 的关键区别：**不要求订单挂任务**，也不推进
    /// 任何进度——它纯粹是末端沟通。骑手这句立刻广播；顾客是否回应由末端窗口
    /// 与订单画像决定（见 [`crate::sim::chat`]），**说了话不等于一定有人回**。
    ///
    /// `action` 是回执里的动作名（`chat_say` / `chat_preset`），只影响客户端
    /// 怎么匹配回执，不影响行为。
    fn do_chat_say(
        &mut self,
        conn_id: ConnId,
        rid: RiderId,
        order_id: OrderId,
        text: String,
        action: &'static str,
    ) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return self.hub.send_ack(
                conn_id,
                &Ack::err(action, code::BAD_REQUEST, "不能发空消息"),
            );
        }
        if text.chars().count() > crate::llm::customer::MAX_REPLY_CHARS {
            return self.hub.send_ack(
                conn_id,
                &Ack::err(action, code::BAD_REQUEST, "消息太长了，说重点"),
            );
        }
        if let Err(e) = self.check_chat_target(rid, order_id) {
            return self.ack_err(conn_id, action, e);
        }

        self.publish(&[SimEvent::ChatMessage {
            order_id,
            from: "rider",
            text,
            kind: "free",
            day: self.world.day,
            sim_minute: self.world.sim_minute,
            compensation_cents: 0,
            fault: "none",
        }]);
        self.hub
            .send_ack(conn_id, &Ack::ok_with(action, json!({ "status": "said" })));
    }

    /// 会话准入：单子存在，且是你的。
    ///
    /// **不检查末端窗口**——骑手想在窗口外补一句「餐放门口了」是合理的，
    /// 硬卡窗口只会让人困惑。
    fn check_chat_target(&self, rid: RiderId, order_id: OrderId) -> Result<(), ClaimError> {
        let Some(order) = self.world.order(order_id) else {
            return Err(ClaimError::OrderNotFound);
        };
        if order.assigned_to != Some(rid) {
            return Err(ClaimError::NotAssignedToYou);
        }
        Ok(())
    }

    /// 顾客开口（**兜底路径**）：立刻广播一句预设话术，不花额度、不等人。
    fn open_chat(&mut self, order_id: OrderId, fallback: String) {
        self.publish(&[SimEvent::ChatMessage {
            order_id,
            from: "customer",
            text: fallback,
            kind: "reply",
            day: self.world.day,
            sim_minute: self.world.sim_minute,
            compensation_cents: 0,
            fault: "none",
        }]);
    }

    // -----------------------------------------------------------------
    // 顾客对话（末端交付沟通）
    // -----------------------------------------------------------------

    /// 有顾客等着开口、且坑位空着，就发起一次对话调用。
    ///
    /// **与派单决策共用同一个坑位和同一条 96 次预算**：对话真的会挤掉派单的
    /// 额度，这是当初明确接受的取舍。挤不下时**不做替换**——顾客退回一句兜底
    /// 话术，骑手照样能正常跑单。
    fn maybe_start_chat(&mut self) {
        // 排太久的开口语境已经过期（订单可能已送达 / 改派）：先把它们
        // 用兜底话术落地，绝不拿旧语境去花一次模型调用。
        let now = self.world.elapsed_min;
        while self
            .pending_chats
            .front()
            .is_some_and(|p| now.saturating_sub(p.created_min) > CHAT_QUEUE_TTL_MIN)
        {
            if let Some(p) = self.pending_chats.pop_front() {
                self.open_chat(p.order_id, p.fallback);
            }
        }
        if self.pending_chats.is_empty() {
            return;
        }
        // 没配 Key / 大脑没开：不占额度，直接用兜底话术落地。
        if !self.customer.is_enabled() || !self.llm_allowed() {
            self.flush_chat_fallbacks();
            return;
        }
        if self.inflight.is_some() {
            return; // 有别的在飞，下一 tick 再来
        }
        // 用 begin_event 而非 begin：顾客对话是低优先级事件型请求，
        // 不该抢走已经到期的定时层（Director/Station/Rider）的坑位。
        if !self
            .orchestrator
            .begin_event(AiLayer::Customer, &self.world)
        {
            // 额度用完或高优先级层到期：兜底落地，别让顾客永远哑着。
            self.flush_chat_fallbacks();
            return;
        }
        let Some(pending) = self.pending_chats.pop_front() else {
            // 理论上进不来（上面刚判过非空），但坑已经占了，得还回去。
            self.orchestrator.finish(AiLayer::Customer);
            return;
        };
        let tx = self.chat_tx.clone();
        let brain = self.customer.clone();
        let request_id = self.allocate_request_id();
        let fallback = ChatReply::preset("一般", &pending.fallback);
        let fallback_info = InflightFallback::Customer {
            rider_id: pending.rider_id,
            order_id: pending.order_id,
            reply: fallback,
        };
        let handle = tokio::spawn(async move {
            let reply = brain.open(&pending.context, &pending.fallback).await;
            if tx
                .send(ChatInbound {
                    request_id,
                    rider_id: pending.rider_id,
                    order_id: pending.order_id,
                    reply,
                })
                .is_err()
            {
                tracing::debug!("主循环已退出，丢弃这一次顾客回应");
            }
        });
        self.register_request(
            request_id,
            AiLayer::Customer,
            &handle,
            Some(fallback_info),
            None,
        );
    }

    /// 攒着的顾客开口全部用兜底话术落地（**不花额度**）。
    fn flush_chat_fallbacks(&mut self) {
        while let Some(p) = self.pending_chats.pop_front() {
            self.open_chat(p.order_id, p.fallback);
        }
    }

    /// 顾客的回应回来了。
    fn on_chat_reply(&mut self, inbound: ChatInbound) {
        if !self.finish_request(inbound.request_id, AiLayer::Customer) {
            return;
        }
        match inbound.reply.source {
            ReplySource::Rejected => {
                self.orchestrator.record_failure_kind(
                    AiLayer::Customer,
                    crate::llm::LlmFailureKind::InvalidResponse,
                );
                self.orchestrator.record_fallback(AiLayer::Customer);
            }
            ReplySource::Failed(kind) => {
                self.orchestrator
                    .record_failure_kind(AiLayer::Customer, kind);
                self.orchestrator.record_fallback(AiLayer::Customer);
            }
            ReplySource::Llm | ReplySource::Preset => {}
        }
        self.apply_customer_reply(inbound.rider_id, inbound.order_id, inbound.reply);
    }

    /// 顾客说完一句话：**先落地经济后果，再广播**。
    ///
    /// 钱只从「骑手责任」身上出——商家出餐问题不动骑手的账，没人有错则分文不取。
    /// 这是「按责任分摊」的最终落点：LLM 只给看法，金额早在 [`ChatReply`] 里
    /// 被夹取过了，这里只是执行。
    fn apply_customer_reply(&mut self, rid: RiderId, oid: OrderId, reply: ChatReply) {
        let now_min = self.world.elapsed_min;
        let mut fined = 0i64;
        if reply.fault.hits_rider() && reply.compensation_cents > 0 {
            // 先克隆配置：`rider_mut` 要可变借用整个 world，没法再借它的 cfg。
            let cfg = self.world.cfg.clone();
            if let Some(r) = self.world.rider_mut(rid) {
                economy::issue_fine(
                    r,
                    &cfg,
                    reply.compensation_cents,
                    "customer_compensation",
                    format!("顾客索赔：{}", reply.reply),
                    Some(oid),
                    now_min,
                );
            }
            fined = reply.compensation_cents;
        }
        if reply.rating_delta != 0.0 {
            // 先克隆配置：`rider_mut` 要可变借用整个 world，没法再借它的 cfg。
            let cfg = self.world.cfg.clone();
            if let Some(r) = self.world.rider_mut(rid) {
                economy::adjust_rating(&cfg, r, reply.rating_delta);
            }
        }
        if fined > 0 {
            tracing::info!(rider = rid, order = oid, cents = fined, "顾客索赔已扣款");
        }

        self.publish(&[SimEvent::ChatMessage {
            order_id: oid,
            from: "customer",
            text: reply.reply,
            kind: "reply",
            day: self.world.day,
            sim_minute: self.world.sim_minute,
            compensation_cents: fined,
            fault: reply.fault.as_str(),
        }]);
    }

    // -----------------------------------------------------------------
    // 任务对话
    // -----------------------------------------------------------------

    /// 骑手在任务对话里说一句话：立刻回执，判定丢后台。
    fn do_task_message(&mut self, conn_id: ConnId, rid: RiderId, order_id: OrderId, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return self.hub.send_ack(
                conn_id,
                &Ack::err("task_message", code::BAD_REQUEST, "不能发空消息"),
            );
        }

        let Some(order) = self.world.order(order_id) else {
            return self.hub.send_ack(
                conn_id,
                &Ack::err(
                    "task_message",
                    ClaimError::OrderNotFound.code(),
                    "订单不存在",
                ),
            );
        };
        if order.assigned_to != Some(rid) {
            return self.hub.send_ack(
                conn_id,
                &Ack::err(
                    "task_message",
                    ClaimError::NotAssignedToYou.code(),
                    "这不是你的订单",
                ),
            );
        }
        let Some(task) = order.task.clone() else {
            return self.hub.send_ack(
                conn_id,
                &Ack::err("task_message", code::NO_TASK, "这一单没有附加任务"),
            );
        };

        let Some(tpl) = self.world.tasks.iter().find(|t| t.id == task.id).cloned() else {
            // 订单上挂着模板里没有的任务：数据问题，但不该让骑手卡住。
            return self.hub.send_ack(
                conn_id,
                &Ack::err("task_message", code::INTERNAL, "任务模板缺失，请联系管理员"),
            );
        };
        let Some(step_def) = tpl.steps.get(task.step).cloned() else {
            return self.hub.send_ack(
                conn_id,
                &Ack::err(
                    "task_message",
                    code::TASK_FINISHED,
                    "这一单的任务已经走完了",
                ),
            );
        };

        let task_key = TaskStepKey {
            order_id,
            task_id: task.id.clone(),
            step: task.step,
        };
        if !self.pending_task_steps.insert(task_key.clone()) {
            self.hub.send_ack(
                conn_id,
                &Ack::ok_with("task_message", json!({ "status": "judging" })),
            );
            return;
        }

        // 骑手这句先广播出去（本人 + 控制端能收到）
        self.publish(&[SimEvent::TaskMessage {
            order_id,
            from: "rider",
            text: text.clone(),
            step: task.step,
            task_id: task.id.clone(),
        }]);

        let scenario = format!("{}：{}", tpl.name, step_def.rider_prompt);
        let keywords = step_def.completion_keywords.clone();
        let judge = self.judge.clone();
        let tx = self.ruling_tx.clone();
        let step = task.step;
        let task_id = task.id.clone();
        let fallback = PendingRuling {
            request_id: None,
            rider_id: rid,
            order_id,
            step,
            task_id: task_id.clone(),
            rider_text: text.clone(),
            ruling: TaskRuling::from_keywords(&text, &keywords),
        };

        self.hub.send_ack(
            conn_id,
            &Ack::ok_with("task_message", json!({ "status": "judging" })),
        );

        let use_llm = self.judge.is_enabled()
            && self.llm_allowed()
            && self
                .orchestrator
                .begin_event(AiLayer::TaskJudge, &self.world);
        if !use_llm {
            self.on_ruling(fallback);
            return;
        }

        let request_id = self.allocate_request_id();
        let handle = tokio::spawn(async move {
            let ruling = judge.judge(&scenario, &text, &keywords).await;
            let msg = PendingRuling {
                request_id: Some(request_id),
                rider_id: rid,
                order_id,
                step,
                task_id,
                rider_text: text,
                ruling,
            };
            if tx.send(msg).is_err() {
                tracing::debug!("主循环已退出，丢弃这次任务裁决");
            }
        });
        if !self.register_request(
            request_id,
            AiLayer::TaskJudge,
            &handle,
            Some(InflightFallback::Task(fallback.clone())),
            Some(task_key.clone()),
        ) {
            self.on_ruling(fallback);
        }
    }

    /// 后台裁决回来了。**这里是唯一改任务进度的地方。**
    fn on_ruling(&mut self, r: PendingRuling) {
        if let Some(request_id) = r.request_id
            && !self.finish_request(request_id, AiLayer::TaskJudge)
        {
            return;
        }
        match r.ruling.source {
            RulingSource::Failed(kind) => {
                self.orchestrator
                    .record_failure_kind(AiLayer::TaskJudge, kind);
                self.orchestrator.record_fallback(AiLayer::TaskJudge);
            }
            RulingSource::Rejected => {
                self.orchestrator.record_failure_kind(
                    AiLayer::TaskJudge,
                    crate::llm::LlmFailureKind::InvalidResponse,
                );
                self.orchestrator.record_fallback(AiLayer::TaskJudge);
            }
            RulingSource::Llm | RulingSource::Keyword => {}
        }

        let key = TaskStepKey {
            order_id: r.order_id,
            task_id: r.task_id.clone(),
            step: r.step,
        };
        let step_is_current = self
            .world
            .order(r.order_id)
            .filter(|order| order.assigned_to == Some(r.rider_id))
            .and_then(|order| order.task.as_ref())
            .is_some_and(|task| task.id == r.task_id && task.step == r.step && !task.done);
        if !step_is_current {
            self.pending_task_steps.remove(&key);
            tracing::info!(
                order_id = r.order_id,
                task_id = %r.task_id,
                step = r.step,
                "discarded stale task ruling"
            );
            return;
        }

        let mut events = Vec::new();

        if r.ruling.task_done {
            let total_steps = self.step_count(&r.task_id).max(1);
            let Some(order) = self.world.order_mut(r.order_id) else {
                self.pending_task_steps.remove(&key);
                return;
            };
            let Some(task) = order.task.as_mut() else {
                self.pending_task_steps.remove(&key);
                return;
            };
            if task.id != r.task_id || task.step != r.step || task.done {
                self.pending_task_steps.remove(&key);
                return;
            }
            task.step += 1;
            task.done = task.step >= total_steps;
            events.push(SimEvent::TaskMessage {
                order_id: r.order_id,
                from: "system",
                text: format!("✔ {}", r.ruling.reason),
                step: r.step,
                task_id: r.task_id.clone(),
            });

            // 完成奖励：钱进现金。金额来自模板，已经过夹取。
            let reward = self.step_reward(&r.task_id, r.step).unwrap_or(0);
            if reward != 0 {
                if let Some(rider) = self.world.rider_mut(r.rider_id) {
                    economy::credit(rider, reward);
                }
                let (takehome, hourly) = self
                    .world
                    .rider(r.rider_id)
                    .map(|x| (x.takehome_cents(), x.hourly_wage_cents()))
                    .unwrap_or((0, 0));
                events.push(SimEvent::RiderFinance {
                    rider_id: r.rider_id,
                    delta_cents: reward,
                    kind: "task_reward".into(),
                    reason: format!("附加任务完成：{}", r.ruling.reason),
                    takehome_cents: takehome,
                    hourly_wage_cents: hourly,
                });
            }
        } else {
            // 没完成：顾客回一句，或者解释为什么不算。
            let reply = self.customer_reply(&r.task_id, r.step, &r.ruling.reason);
            events.push(SimEvent::TaskMessage {
                order_id: r.order_id,
                from: "customer",
                text: reply,
                step: r.step,
                task_id: r.task_id.clone(),
            });

            // 判定给的扣分要真的落到账上。`TaskRuling::sanitize` 已把 penalty 夹到
            // [0,500]，这里走与罚单完全相同的 economy 路径：扣钱、记流水、掉情绪、
            // 写 ledger，并给控制端一条财务事件。`0` 时什么都不做。
            let penalty = r.ruling.penalty_cents.max(0);
            if penalty > 0 {
                let cfg = self.world.cfg.clone();
                let now_min = self.world.elapsed_min;
                let rider_id = r.rider_id;
                let order_id = r.order_id;
                let reason = format!("附加任务未达标：{}", r.ruling.reason);
                if let Some(rider) = self.world.rider_mut(rider_id) {
                    economy::issue_fine(
                        rider,
                        &cfg,
                        penalty,
                        "task_penalty",
                        reason.clone(),
                        Some(order_id),
                        now_min,
                    );
                    let (takehome, hourly) = (rider.takehome_cents(), rider.hourly_wage_cents());
                    events.push(SimEvent::RiderFinance {
                        rider_id,
                        delta_cents: -penalty,
                        kind: "task_penalty".into(),
                        reason,
                        takehome_cents: takehome,
                        hourly_wage_cents: hourly,
                    });
                }
            }
        }
        self.pending_task_steps.remove(&key);

        // 判定带来的评分变化（`TaskRuling` 已经把它夹到 [-0.1, 0.1]）
        if r.ruling.rating_delta != 0.0 {
            let cfg = self.world.cfg.clone();
            if let Some(rider) = self.world.rider_mut(r.rider_id) {
                economy::adjust_rating(&cfg, rider, r.ruling.rating_delta);
            }
        }

        self.publish(&events);
        tracing::debug!(
            rider_id = r.rider_id,
            order_id = r.order_id,
            done = r.ruling.task_done,
            source = r.ruling.source.as_str(),
            text = %r.rider_text,
            "任务裁决完成"
        );
    }

    fn step_count(&self, task_id: &str) -> usize {
        self.world
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .map(|t| t.steps.len())
            .unwrap_or(1)
    }

    fn step_reward(&self, task_id: &str, step: usize) -> Option<i64> {
        self.world
            .tasks
            .iter()
            .find(|t| t.id == task_id)?
            .steps
            .get(step)
            .map(|s| s.reward_cents)
    }

    /// 从模板里挑一句顾客回话。**走世界自己的固定种子 RNG**，
    /// 所以同一局重放出来的对话完全一致。
    fn customer_reply(&mut self, task_id: &str, step: usize, fallback: &str) -> String {
        use rand::RngExt;
        let candidates = self
            .world
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .and_then(|t| t.steps.get(step))
            .map(|s| s.customer_responses.clone())
            .unwrap_or_default();
        if candidates.is_empty() {
            return fallback.to_string();
        }
        let idx = self.world.rng.random_range(0..candidates.len());
        candidates[idx].clone()
    }
}

/// 从库里读回控制台存过的 LLM 配置。没 Key 就当没配过。
fn load_llm_config(store: &Store) -> Option<LlmConfig> {
    fn non_empty(s: Option<String>) -> Option<String> {
        s.filter(|s| !s.trim().is_empty())
    }

    let api_key = non_empty(store.meta("llm_api_key").ok().flatten())?;
    let mut cfg = LlmConfig::default();
    cfg.api_key = api_key;
    if let Some(u) = non_empty(store.meta("llm_base_url").ok().flatten()) {
        cfg.base_url = crate::llm::normalize_base_url(&u);
    }
    if let Some(m) = non_empty(store.meta("llm_model").ok().flatten()) {
        cfg.model = m;
    }
    Some(cfg)
}

/// 从库里读回控制台存过的分层模型。
///
/// 只要库里**存过这一项**就认（哪怕是空对象）——那代表人在控制台上
/// 明确设定过的状态，不该被环境变量覆盖回去。
fn load_layer_models(store: &Store) -> Option<LayerModels> {
    let raw = store.meta("llm_layer_models").ok().flatten()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(LayerModels::from_json(&value))
}

/// 从库里读回骑手名单。解析失败就当没存过。
fn load_rider_names(store: &Store) -> Option<Vec<String>> {
    let raw = store.meta("rider_names").ok().flatten()?;
    serde_json::from_str::<Vec<String>>(&raw).ok()
}

/// 消息 → 协议里的动作名。给「不是骑手身份」的拒绝回执用。
///
/// 拆出 [`Self::rider_action`] 之后，权限兜底只需要知道**是哪条消息**，
/// 不再逐分支硬编码字符串。控制端的同类需求走 [`App::control`]，
/// 它自己带 action 参数，不依赖这里。
fn client_action_name(msg: &ClientMessage) -> &'static str {
    use ClientMessage as M;
    match msg {
        M::Hello { .. } => "hello",
        M::Resync => "resync",
        M::Ping => "ping",
        M::Claim { .. } => "claim",
        M::Reject { .. } => "reject",
        M::AcceptAssign { .. } => "accept_assign",
        M::Urge { .. } => "urge",
        M::ReportIncident { .. } => "report_incident",
        M::ArriveShop { .. } => "arrive_shop",
        M::ArriveCustomer { .. } => "arrive_customer",
        M::Deliver { .. } => "deliver",
        M::SetOnline { .. } => "set_online",
        M::SetSpeedMode { .. } => "set_speed_mode",
        M::SetPosition { .. } => "set_position",
        M::ChangePassword { .. } => "change_password",
        M::TaskMessage { .. } => "task_message",
        M::ChatSay { .. } => "chat_say",
        M::ChatPreset { .. } => "chat_preset",
        M::SetPaused { .. } => "set_paused",
        M::SetSpeedMultiplier { .. } => "set_speed_multiplier",
        M::SetWeather { .. } => "set_weather",
        M::SetCommissionRate { .. } => "set_commission_rate",
        M::ForceAssign { .. } => "force_assign",
        M::Reassign { .. } => "reassign",
        M::SetLlmEnabled { .. } => "set_llm_enabled",
        M::SetConfig { .. } => "set_config",
        M::SetRiderOnline { .. } => "set_rider_online",
        M::SetRealtime { .. } => "set_realtime",
        M::StopServer => "stop_server",
        M::RenameRider { .. } => "rename_rider",
        M::SetRiderNames { .. } => "set_rider_names",
        M::SetLlmConfig { .. } => "set_llm_config",
        M::ListModels => "list_models",
        M::AiQuery => "ai_query",
        M::SetAi { .. } => "set_ai",
        M::RejectAi { .. } => "reject_ai",
        M::CreateOrder { .. } => "create_order",
        M::ResetRiderWallet { .. } => "reset_rider_wallet",
    }
}

/// 兜底：按 UTC 折算「当日第几分钟」（0..1439）。
///
/// 只有控制端没给 `wall_minute` 时才用得上，所以不为了对齐钟表引入时区库——
/// 宁可差几个时区，也不给本地模拟器加一个依赖。
fn utc_minute_of_day() -> u32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ((secs % 86_400) / 60) as u32
}

#[cfg(test)]
mod tests;
