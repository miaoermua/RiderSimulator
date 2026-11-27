//! 三层 AI 的统一编排器（《三层AI架构设计》§2）。
//!
//! ## 它是唯一出口
//!
//! 骑手 AI、站长 AI、烽火台 AI 都要打 HTTP，如果各打各的，就会出现
//! 「三层同时超时、互相挤掉配额、日志里全是重试」。所以系统里**只留一个口子**：
//! 所有层都来找 [`AiOrchestrator`]，由它统一决定「这一 tick 轮到谁」。
//!
//! ```text
//! ┌─────────────────────────┐
//! │    AiOrchestrator       │  预算 / 频率 / 并发 统一管
//! └────────────┬────────────┘
//!   ┌──────────┼──────────┐
//! RiderBrain  StationBrain  DirectorBrain
//! ```
//!
//! ## 三条硬约束
//!
//! 1. **按间隔节流**：每层有各自的最小间隔（骑手 8 分钟、站长 20、烽火台 60）；
//! 2. **总预算封顶**：跨层累计，`calls_today >= max_calls_per_day` 就谁都不调；
//! 3. **同一时刻只允许一个在飞**：否则三层抢配额，谁都拿不到完整的 3 秒超时预算。
//!
//! 优先级是 `Director > Station > Rider`——世界不推进（天气/事件），底下两层全白搭。
//! 高优先级的层到期就该它先调，不被低优先级挤占。
//!
//! ## 本层不碰世界
//!
//! 这里只做「该不该调、轮到谁」的算术（[`AiOrchestrator::next_due`] 是**只读**的，
//! 可以在 tick 循环里放心调）。真正调 LLM、校验、写回世界由各层自己的 brain 负责，
//! 写回前一律过 [`super::protocol::validate_decision`]。

use crate::sim::world::World;

use super::{
    brain::Throttle,
    client::{LlmClient, LlmConfig},
    opportunity::{Opportunity, OpportunityBoard, OpportunityReason, OpportunityVerdict},
};

/// 一天的跨层总调用预算。默认 96 次——够三层按间隔各跑一阵，又不至于烧穿配额。
///
/// 参考《三层AI架构设计》§控制端「调用：22/96」。单层战术大脑的 24 次上限
/// 在这里不适用：那是一个层的预算，这里是三层的总和。
pub const DEFAULT_MAX_CALLS_PER_DAY: u32 = 96;

/// AI 层标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AiLayer {
    Rider,
    Station,
    Director,
    /// 末端顾客对话。**事件驱动，不参与轮询**——它由「到门口了、顾客想开口」
    /// 触发，没有「到点没到点」的概念，所以不在 [`AiLayer::ALL`] 里。
    ///
    /// 但它**共用同一个并发坑位和同一条 96 次预算**：对话真的会挤掉派单决策的
    /// 额度，这是当初明确接受的取舍（见 `DEFAULT_MAX_CALLS_PER_DAY`）。
    Customer,
    /// 任务裁决。事件触发，不参与轮询，但请求仍受全局并发与预算治理。
    TaskJudge,
}

impl AiLayer {
    /// 按**优先级**排好的三层（Director 最优先）。遍历调度时用这个顺序。
    ///
    /// **刻意不含 `Customer`**：这一份是给 [`AiOrchestrator::next_due`] 定时轮询
    /// 用的，把事件驱动的顾客对话塞进来会让它每次调度都「到期」而抢走轮次。
    pub const ALL: [AiLayer; 3] = [AiLayer::Director, AiLayer::Station, AiLayer::Rider];

    /// 层的优先级。数字越小越优先——预算不够时保高优先级。
    pub fn priority(self) -> u8 {
        match self {
            // 导演 > 站长 > 骑手：世界不推进，底下全白搭
            AiLayer::Director => 0,
            AiLayer::Station => 1,
            AiLayer::Rider => 2,
            // 对话垫底：它只影响单笔体验，挤掉世界推进不划算。
            AiLayer::Customer => 3,
            AiLayer::TaskJudge => 4,
        }
    }

    /// 建议的最小调用间隔（模拟分钟）。
    pub fn min_interval_min(self) -> u32 {
        match self {
            AiLayer::Director => 60,
            AiLayer::Station => 20,
            AiLayer::Rider => 8,
            // 不轮询，这个值不会被读到。
            AiLayer::Customer => 0,
            AiLayer::TaskJudge => 0,
        }
    }

    /// 对外短码（控制端 / 事件用）。
    pub fn key(self) -> &'static str {
        match self {
            AiLayer::Rider => "rider",
            AiLayer::Station => "station",
            AiLayer::Director => "director",
            AiLayer::Customer => "customer",
            AiLayer::TaskJudge => "task_judge",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s {
            "rider" => Some(AiLayer::Rider),
            "station" => Some(AiLayer::Station),
            "director" | "beacon" => Some(AiLayer::Director),
            "customer" | "chat" => Some(AiLayer::Customer),
            "task_judge" => Some(AiLayer::TaskJudge),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AiLayer::Rider => "骑手 AI",
            AiLayer::Station => "站长 AI",
            AiLayer::Director => "烽火台 AI",
            AiLayer::Customer => "顾客对话",
            AiLayer::TaskJudge => "任务裁决",
        }
    }

    /// 数组下标。三种数组（`throttles` / `enabled` / `layer_stats`）都靠它定位。
    ///
    /// 显式写出来，**不依赖枚举声明顺序**——哪天有人重排了 variant，
    /// 这里也不会悄悄错位。
    ///
    /// `Customer` 在末尾，所以三层的老下标 0/1/2 不受影响。
    fn index(self) -> usize {
        match self {
            AiLayer::Rider => 0,
            AiLayer::Station => 1,
            AiLayer::Director => 2,
            AiLayer::Customer => 3,
            AiLayer::TaskJudge => 4,
        }
    }
}

/// 单层的调用统计，给控制端的「预算与质量」面板用。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayerStats {
    /// 真正打出去的请求数（含失败）。
    pub calls: u64,
    pub failures: u64,
    /// 被采纳并写回世界的决策条数。
    pub applied: u64,
    /// 被校验层丢弃的条数。
    pub dropped: u64,
    /// 回退到算法的次数（超时 / 非法 JSON / 全被丢弃）。
    pub fallbacks: u64,
    pub timeouts: u64,
    pub rate_limited: u64,
    pub provider_errors: u64,
    pub invalid_json: u64,
    pub invalid_output: u64,
    pub no_action: u64,
    pub cancelled: u64,
    pub stale_results: u64,
}

impl LayerStats {
    /// 这一层的成功率（0.0~1.0）。没调过算 1.0——「没出错」比「没数据」更贴切。
    pub fn success_rate(&self) -> f32 {
        if self.calls == 0 {
            return 1.0;
        }
        let ok = self.calls.saturating_sub(self.failures);
        ok as f32 / self.calls as f32
    }
}

/// 统一编排器。**系统里唯一的 LLM 调用出口。**
pub struct AiOrchestrator {
    /// 三层共享同一个 HTTP 客户端（内部是 Arc，clone 便宜）。
    client: Option<LlmClient>,
    /// 各层独立的节流器。`Customer` 那一格不用（它不轮询），但下标要保持对齐。
    throttles: [Throttle; 5],
    /// 当前在飞的那一层。同一时刻只允许一个请求。
    inflight: Option<AiLayer>,
    /// 各层的开关。关掉的层不参与调度（控制台「三层开关」/ 未实现的层先关）。
    enabled: [bool; 5],
    /// 预算所属的「天」。跨天自动重置 `calls_today`。
    day: u32,
    /// 今日总调用数（跨层累计）。
    calls_today: u32,
    max_calls_per_day: u32,
    /// 各层统计（含 `Customer`）。
    layer_stats: [LayerStats; 5],
    /// 最近一次的说明，给控制端。
    last_note: String,
    /// 问题驱动的机会登记板。世界稳定时它是空的 → `next_due_opportunistic` 返回
    /// `None`，AI 保持安静。它只持有轻量票据，payload 仍在各 brain 里现算。
    opportunities: OpportunityBoard,
    /// 是否启用「问题驱动门禁」。默认开；关掉时 `next_due_opportunistic` 退回
    /// 旧的纯到点逻辑（兼容旧行为 / 便于对照）。
    opportunity_gate: bool,
}

impl std::fmt::Debug for AiOrchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiOrchestrator")
            .field("enabled", &self.client.is_some())
            .field("inflight", &self.inflight)
            .field("calls_today", &self.calls_today)
            .field("max_calls_per_day", &self.max_calls_per_day)
            .finish()
    }
}

impl AiOrchestrator {
    /// 没有客户端 = 关闭状态。`next_due` 永远返回 `None`，所有层退回算法。
    pub fn new(client: Option<LlmClient>) -> Self {
        Self::with_budget(client, DEFAULT_MAX_CALLS_PER_DAY)
    }

    pub fn with_budget(client: Option<LlmClient>, max_calls_per_day: u32) -> Self {
        Self {
            client,
            throttles: std::array::from_fn(|_| Throttle::new(u32::MAX)),
            inflight: None,
            enabled: [true; 5],
            day: 0,
            calls_today: 0,
            max_calls_per_day,
            layer_stats: [LayerStats::default(); 5],
            last_note: String::new(),
            opportunities: OpportunityBoard::default(),
            opportunity_gate: true,
        }
    }

    /// 从一份显式配置建（控制台填的 Key 走这条路）。没 Key 就是关闭状态。
    pub fn from_config(cfg: &LlmConfig) -> Self {
        Self::new(LlmClient::new(cfg.clone()).ok())
    }

    /// 显式关掉。
    pub fn disabled() -> Self {
        Self::new(None)
    }

    pub fn is_enabled(&self) -> bool {
        self.client.is_some()
    }

    /// 共享的 HTTP 客户端。各层 brain 用它发请求。
    pub fn client(&self) -> Option<&LlmClient> {
        self.client.as_ref()
    }

    pub fn max_calls_per_day(&self) -> u32 {
        self.max_calls_per_day
    }

    /// 今日已用额度。**跨天自动从零算起**，所以它是 `&self` 的只读判断。
    pub fn calls_today(&self, day: u32) -> u32 {
        self.calls_today_for(day)
    }

    /// 还剩几次额度。
    pub fn remaining_budget(&self, day: u32) -> u32 {
        self.max_calls_per_day
            .saturating_sub(self.calls_today_for(day))
    }

    fn calls_today_for(&self, day: u32) -> u32 {
        if self.day == day { self.calls_today } else { 0 }
    }

    pub fn inflight(&self) -> Option<AiLayer> {
        self.inflight
    }

    /// 这一层是否启用。关掉的层不参与调度。
    pub fn layer_enabled(&self, layer: AiLayer) -> bool {
        self.enabled[layer.index()]
    }

    /// 开 / 关一层。控制台的三层开关与「未实现的层先关」都走这里。
    pub fn set_layer_enabled(&mut self, layer: AiLayer, on: bool) {
        self.enabled[layer.index()] = on;
    }

    pub fn stats(&self, layer: AiLayer) -> LayerStats {
        self.layer_stats[layer.index()]
    }

    /// 三层（**不含顾客对话**）的统计。
    ///
    /// 刻意只返回三个：控制台的「预算与质量」面板按三层渲染，
    /// 对话层另有 [`AiOrchestrator::customer_stats`]，免得面板要跟着改。
    pub fn all_stats(&self) -> [LayerStats; 3] {
        [
            self.layer_stats[0],
            self.layer_stats[1],
            self.layer_stats[2],
        ]
    }

    /// 顾客对话层的统计。它不在 [`AiLayer::ALL`] 里，所以单独取。
    pub fn customer_stats(&self) -> LayerStats {
        self.layer_stats[AiLayer::Customer.index()]
    }

    pub fn task_judge_stats(&self) -> LayerStats {
        self.layer_stats[AiLayer::TaskJudge.index()]
    }

    pub fn last_note(&self) -> &str {
        &self.last_note
    }

    /// 记一条说明，给控制端解释「这一轮为什么没调 / 调了什么」。
    pub fn note(&mut self, note: impl Into<String>) {
        self.last_note = note.into();
    }

    /// 清空全部节流与统计（换局时用——旧的间隔记录对应的是旧世界）。
    pub fn reset(&mut self) {
        for t in &mut self.throttles {
            t.reset();
        }
        self.inflight = None;
        self.calls_today = 0;
        self.layer_stats = [LayerStats::default(); 5];
        self.last_note.clear();
        self.opportunities.clear();
    }

    /// **这一 tick 该不该调？调哪一层？** 只读判断，可以在 tick 循环里放心调。
    ///
    /// 优先级：Director > Station > Rider。高优先级的层到了间隔就该它调，
    /// 不被低优先级挤占。
    pub fn next_due(&self, world: &World) -> Option<AiLayer> {
        // 没客户端：没什么可调的
        self.client.as_ref()?;
        // 同一时刻只允许一个在飞
        if self.inflight.is_some() {
            return None;
        }
        // 今日总预算封顶（跨层累计）
        if self.calls_today_for(world.day) >= self.max_calls_per_day {
            return None;
        }
        // 按优先级顺序检查
        AiLayer::ALL.into_iter().find(|&l| self.layer_due(l, world))
    }

    /// 这一层到点了吗？
    fn layer_due(&self, layer: AiLayer, world: &World) -> bool {
        if !self.enabled[layer.index()] {
            return false;
        }
        let t = &self.throttles[layer.index()];
        t.minutes_since_last(world.day, world.sim_minute) >= layer.min_interval_min()
    }

    // ---- 问题驱动决策机会 -------------------------------------------------

    /// 是否启用问题驱动门禁（默认开）。
    pub fn opportunity_gate(&self) -> bool {
        self.opportunity_gate
    }

    pub fn set_opportunity_gate(&mut self, on: bool) {
        self.opportunity_gate = on;
    }

    /// 机会板的只读视图（控制端展示；最新在最前）。
    pub fn opportunities(&self) -> Vec<serde_json::Value> {
        self.opportunities.snapshot()
    }

    /// 登记一张机会票据。返回的 bool 表示是否新增（false = 合并进已有）。
    pub fn submit_opportunity(&mut self, opp: Opportunity) -> bool {
        self.opportunities.submit(opp)
    }

    /// 世界状态变化后取消一张机会。
    pub fn cancel_opportunity(&mut self, reason: OpportunityReason, subject: &str) -> bool {
        self.opportunities.cancel(reason, subject)
    }

    /// 清掉过期机会。返回清理数量。
    pub fn expire_opportunities(&mut self, now_min: u64) -> usize {
        self.opportunities.expire(now_min)
    }

    /// **问题驱动版调度**：只有「有真实机会 + 过了冷却 + 预算/并发允许」才返回一层。
    ///
    /// 与 [`Self::next_due`] 的差别是：后者只要到点就返回，世界再平静也会调；
    /// 这里在世界稳定（机会板空）时返回 `None`，AI 保持沉默。`min_interval_min`
    /// 从「触发源」降级为「冷却」——两次真实决策之间的最短间隔，防抖而非找活干。
    ///
    /// 门禁关掉时退回 `next_due`，保留旧行为便于对照与排障。
    pub fn next_due_opportunistic(&self, world: &World, now_min: u64) -> Option<AiLayer> {
        if !self.opportunity_gate {
            return self.next_due(world);
        }
        self.client.as_ref()?;
        if self.inflight.is_some() {
            return None;
        }
        if self.calls_today_for(world.day) >= self.max_calls_per_day {
            return None;
        }
        // 按层优先级顺序（Director > Station > Rider）找第一张就绪的机会。
        AiLayer::ALL.into_iter().find(|&l| {
            if !self.enabled[l.index()] {
                return false;
            }
            let since = self.throttles[l.index()].minutes_since_last(world.day, world.sim_minute);
            self.opportunities
                .has_ready(l, l.min_interval_min(), since, now_min)
        })
    }

    /// 消费一张就绪机会，返回它携带的触发原因/上下文，给决策追踪用。
    /// 应当在 `next_due_opportunistic` 返回该层、且 `begin` 成功之后调用。
    pub fn take_opportunity(
        &mut self,
        layer: AiLayer,
        world: &World,
        now_min: u64,
    ) -> Option<Opportunity> {
        let since = self.throttles[layer.index()].minutes_since_last(world.day, world.sim_minute);
        self.opportunities
            .take_ready(layer, layer.min_interval_min(), since, now_min)
    }

    /// 当前在飞机会的 id。决策追踪用它精确关联，杜绝串线。
    pub fn inflight_opportunity_id(&self) -> Option<u64> {
        self.opportunities.inflight_id()
    }

    /// 机会随请求结束：**按结果写入抑制表**。
    ///
    /// 必须在请求有最终结局时调用（成功落地 / No-op / 超时 / 取消）。
    /// `cooldown` 由调用方按结局给：NoOp/Applied 长、Failed 短。
    pub fn finish_opportunity(
        &mut self,
        opportunity_id: u64,
        verdict: OpportunityVerdict,
        now_min: u64,
    ) -> Option<u64> {
        self.opportunities.finish(opportunity_id, verdict, now_min)
    }

    /// 请求没发出去（prepare / begin 失败）：按 id 归还机会并有限退避。
    pub fn abandon_opportunity(&mut self, opportunity_id: u64, now_min: u64) -> Option<u64> {
        self.opportunities.abandon(opportunity_id, now_min)
    }

    pub fn suppressed_opportunities(&self) -> u64 {
        self.opportunities.suppressed_count()
    }

    /// 占坑：标记某层开始调，并扣一次总额度。**必须在真正发请求之前调用**——
    /// 否则一次超时会导致同一间隔内反复重试。
    ///
    /// 返回 `false` 表示这次没占上（已有在飞请求，或预算用完），调用方应放弃。
    pub fn begin(&mut self, layer: AiLayer, world: &World) -> bool {
        // 事件型入口（Customer / TaskJudge）直接走 begin，绕过了 layer_due 里的
        // enabled 检查。关掉的层必须在闸门这里就被挡住，否则控制台关掉某一层
        // 后它仍能占坑、扣预算、发请求。
        if !self.enabled[layer.index()] {
            return false;
        }
        if self.inflight.is_some() {
            return false;
        }
        if self.calls_today_for(world.day) >= self.max_calls_per_day {
            return false;
        }
        self.roll_to(world.day);
        self.throttles[layer.index()].begin(world.day, world.sim_minute);
        self.calls_today += 1;
        self.layer_stats[layer.index()].calls += 1;
        self.inflight = Some(layer);
        true
    }

    /// 事件型低优先级请求不得抢占当前已到期的定时层。
    pub fn begin_event(&mut self, layer: AiLayer, world: &World) -> bool {
        if self
            .next_due(world)
            .is_some_and(|due| due.priority() < layer.priority())
        {
            return false;
        }
        self.begin(layer, world)
    }

    /// **跳过一层的这一轮**：推进它的间隔记账，但不扣预算、不占并发、不记调用。
    ///
    /// 给「搭车」的层用——站长层的限单 / 强派跟着骑手层那一轮请求一起下发
    /// （见 [`super::protocol`] 的 `station_ops`），它自己没有请求要发。必须记掉
    /// 间隔：不然它永远「到期」，`next_due` 每次都返回它，骑手层再也轮不上。
    pub fn skip_interval(&mut self, layer: AiLayer, world: &World) {
        self.roll_to(world.day);
        self.throttles[layer.index()].skip(world.day, world.sim_minute);
    }

    /// 收尾：清掉在飞标记。HTTP 结果回来后（无论成败）都要调。
    pub fn finish(&mut self, layer: AiLayer) {
        if self.inflight == Some(layer) {
            self.inflight = None;
        }
    }

    /// 记一次失败，并清除在飞标记（失败也是一轮的结束）。
    pub fn fail(&mut self, layer: AiLayer) {
        self.layer_stats[layer.index()].failures += 1;
        self.finish(layer);
    }

    pub fn record_failure_kind(&mut self, layer: AiLayer, kind: super::client::LlmFailureKind) {
        let stats = &mut self.layer_stats[layer.index()];
        stats.failures += 1;
        match kind {
            super::client::LlmFailureKind::Timeout => stats.timeouts += 1,
            super::client::LlmFailureKind::RateLimited => stats.rate_limited += 1,
            super::client::LlmFailureKind::Provider => stats.provider_errors += 1,
            super::client::LlmFailureKind::InvalidJson => stats.invalid_json += 1,
            super::client::LlmFailureKind::InvalidResponse => stats.invalid_output += 1,
        }
    }

    pub fn record_no_action(&mut self, layer: AiLayer) {
        self.layer_stats[layer.index()].no_action += 1;
    }

    pub fn record_cancel(&mut self, layer: AiLayer) {
        self.layer_stats[layer.index()].cancelled += 1;
        self.finish(layer);
    }

    pub fn record_stale(&mut self, layer: AiLayer) {
        self.layer_stats[layer.index()].stale_results += 1;
    }

    /// 记一次回退到算法。
    pub fn record_fallback(&mut self, layer: AiLayer) {
        self.layer_stats[layer.index()].fallbacks += 1;
    }

    /// 记一轮的采纳 / 丢弃条数。
    pub fn record_verdict(&mut self, layer: AiLayer, applied: u64, dropped: u64) {
        let s = &mut self.layer_stats[layer.index()];
        s.applied += applied;
        s.dropped += dropped;
    }

    /// 跨天重置额度与间隔记录。
    fn roll_to(&mut self, day: u32) {
        if self.day != day {
            self.day = day;
            self.calls_today = 0;
            for t in &mut self.throttles {
                t.reset();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{config::SimConfig, world::World};

    fn world() -> World {
        World::new_for_test(SimConfig::default(), 7)
    }

    /// 造一个「有客户端」的编排器。构建 reqwest Client 不发网络，离线可用。
    fn orchestrated(budget: u32) -> AiOrchestrator {
        let client = LlmClient::new(LlmConfig::new("test-key")).ok();
        AiOrchestrator::with_budget(client, budget)
    }

    #[test]
    fn disabled_orchestrator_never_schedules() {
        let w = world();
        let orch = AiOrchestrator::disabled();
        assert!(!orch.is_enabled());
        assert_eq!(orch.next_due(&w), None);
        assert_eq!(orch.remaining_budget(w.day), DEFAULT_MAX_CALLS_PER_DAY);
    }

    #[test]
    fn priority_orders_director_over_station_over_rider() {
        assert_eq!(AiLayer::Director.priority(), 0);
        assert_eq!(AiLayer::Station.priority(), 1);
        assert_eq!(AiLayer::Rider.priority(), 2);
        // ALL 就是按优先级排好的
        assert_eq!(
            AiLayer::ALL.map(|l| l.priority()),
            [0, 1, 2],
            "ALL 必须按优先级降序排列"
        );
    }

    #[test]
    fn intervals_match_the_design() {
        assert_eq!(AiLayer::Director.min_interval_min(), 60);
        assert_eq!(AiLayer::Station.min_interval_min(), 20);
        assert_eq!(AiLayer::Rider.min_interval_min(), 8);
        assert_eq!(AiLayer::TaskJudge.min_interval_min(), 0);
    }

    #[test]
    fn first_tick_schedules_the_highest_priority_layer() {
        let w = world();
        let orch = orchestrated(96);
        // 从没见过任何层 → 全部到期 → 返回最优先的 Director
        assert_eq!(orch.next_due(&w), Some(AiLayer::Director));
    }

    #[test]
    fn a_layer_is_not_due_again_until_its_interval_elapses() {
        let mut w = world();
        w.day = 1;
        w.sim_minute = 0;
        let mut orch = orchestrated(96);

        assert!(orch.begin(AiLayer::Director, &w));
        orch.finish(AiLayer::Director);

        // 刚调完：60 分钟间隔内不再轮到它
        assert!(!orch.layer_due(AiLayer::Director, &w));
        w.sim_minute = 59;
        assert!(!orch.layer_due(AiLayer::Director, &w));
        w.sim_minute = 60;
        assert!(orch.layer_due(AiLayer::Director, &w));
    }

    #[test]
    fn higher_priority_is_checked_before_lower_when_both_due() {
        let mut w = world();
        w.day = 1;
        w.sim_minute = 0;
        let mut orch = orchestrated(96);

        // 让 Director 刚调过（距离下次还有 60 分钟），于是轮到 Station
        assert!(orch.begin(AiLayer::Director, &w));
        orch.finish(AiLayer::Director);

        assert_eq!(
            orch.next_due(&w),
            Some(AiLayer::Station),
            "Director 未到期时该轮到次优先的 Station"
        );

        // 站长也调过之后轮到骑手
        assert!(orch.begin(AiLayer::Station, &w));
        orch.finish(AiLayer::Station);
        assert_eq!(orch.next_due(&w), Some(AiLayer::Rider));

        // 三个都调过 → 这一 tick 没事干
        assert!(orch.begin(AiLayer::Rider, &w));
        orch.finish(AiLayer::Rider);
        assert_eq!(orch.next_due(&w), None);
    }

    #[test]
    fn only_one_request_may_be_inflight() {
        let w = world();
        let mut orch = orchestrated(96);

        assert!(orch.begin(AiLayer::Director, &w));
        // 已经有在飞的请求：什么都不调度，也占不到新坑
        assert!(orch.inflight().is_some());
        assert_eq!(orch.next_due(&w), None);
        assert!(!orch.begin(AiLayer::Station, &w), "在飞时不能再占坑");

        orch.finish(AiLayer::Director);
        assert_eq!(orch.inflight(), None);
        // 收尾后又能调度了（Station 还没调过）
        assert_eq!(orch.next_due(&w), Some(AiLayer::Station));
    }

    #[test]
    fn total_budget_caps_across_layers() {
        let mut w = world();
        w.day = 1;
        let mut orch = orchestrated(2);

        assert!(orch.begin(AiLayer::Director, &w));
        orch.finish(AiLayer::Director);
        // 逐个间隔推进，让每层都可再调
        w.sim_minute += 60;
        assert!(orch.begin(AiLayer::Station, &w));
        orch.finish(AiLayer::Station);

        assert_eq!(orch.calls_today(w.day), 2);
        assert_eq!(orch.remaining_budget(w.day), 0);
        // 额度用完：谁都不再调度
        w.sim_minute += 60;
        assert_eq!(orch.next_due(&w), None);
        assert!(!orch.begin(AiLayer::Rider, &w), "预算用完不该能占坑");
    }

    #[test]
    fn task_judge_uses_global_budget_and_yields_to_due_scheduled_layers() {
        let w = world();
        let mut orch = orchestrated(1);

        assert!(
            !orch.begin_event(AiLayer::TaskJudge, &w),
            "event-driven task judging must not jump ahead of a due Director request"
        );
        assert_eq!(orch.calls_today(w.day), 0);

        for layer in AiLayer::ALL {
            orch.set_layer_enabled(layer, false);
        }
        assert!(orch.begin_event(AiLayer::TaskJudge, &w));
        assert_eq!(orch.calls_today(w.day), 1);
        assert_eq!(orch.inflight(), Some(AiLayer::TaskJudge));
        assert!(!orch.begin(AiLayer::Customer, &w));
        orch.finish(AiLayer::TaskJudge);
        assert_eq!(orch.remaining_budget(w.day), 0);
    }

    #[test]
    fn request_failures_keep_provider_categories() {
        let w = world();
        let mut orch = orchestrated(2);
        assert!(orch.begin(AiLayer::TaskJudge, &w));
        orch.record_failure_kind(
            AiLayer::TaskJudge,
            super::super::client::LlmFailureKind::RateLimited,
        );
        orch.finish(AiLayer::TaskJudge);
        assert_eq!(orch.task_judge_stats().failures, 1);
        assert_eq!(orch.task_judge_stats().rate_limited, 1);
        assert_eq!(orch.task_judge_stats().timeouts, 0);
    }

    #[test]
    fn budget_resets_on_a_new_day() {
        let mut w = world();
        w.day = 1;
        let mut orch = orchestrated(1);

        assert!(orch.begin(AiLayer::Director, &w));
        orch.finish(AiLayer::Director);
        assert_eq!(orch.remaining_budget(1), 0);
        assert_eq!(orch.next_due(&w), None);

        // 跨天：额度与间隔记录都清空，Director 又能调
        w.day = 2;
        w.sim_minute = 0;
        assert_eq!(orch.remaining_budget(2), 1);
        assert_eq!(orch.next_due(&w), Some(AiLayer::Director));
    }

    #[test]
    fn layer_stats_accumulate_independently() {
        let w = world();
        let mut orch = orchestrated(96);

        assert!(orch.begin(AiLayer::Rider, &w));
        orch.fail(AiLayer::Rider);
        orch.record_fallback(AiLayer::Rider);
        orch.record_verdict(AiLayer::Rider, 3, 1);

        let s = orch.stats(AiLayer::Rider);
        assert_eq!(s.calls, 1);
        assert_eq!(s.failures, 1);
        assert_eq!(s.fallbacks, 1);
        assert_eq!(s.applied, 3);
        assert_eq!(s.dropped, 1);
        assert_eq!(s.success_rate(), 0.0);

        // 其它层不受影响
        assert_eq!(orch.stats(AiLayer::Station), LayerStats::default());
        // 失败已经清掉了在飞标记
        assert_eq!(orch.inflight(), None);
    }

    #[test]
    fn a_disabled_layer_is_skipped() {
        let w = world();
        let mut orch = orchestrated(96);
        // 关掉最高优先级的 Director，就该轮到 Station
        orch.set_layer_enabled(AiLayer::Director, false);
        assert!(!orch.layer_enabled(AiLayer::Director));
        assert_eq!(orch.next_due(&w), Some(AiLayer::Station));

        // 三层全关 → 什么都不调
        for l in AiLayer::ALL {
            orch.set_layer_enabled(l, false);
        }
        assert_eq!(orch.next_due(&w), None);

        // 事件型入口绕过 layer_due 直接调 begin / begin_event，闸门也必须拦住。
        // 否则控制台关掉一层后，它仍能占坑、扣预算、发请求。
        // TaskJudge 不在 ALL 里，得单独关掉才能验证它的 begin_event 同样被拦。
        orch.set_layer_enabled(AiLayer::TaskJudge, false);
        assert!(!orch.begin(AiLayer::Rider, &w));
        assert!(!orch.begin_event(AiLayer::TaskJudge, &w));
        assert_eq!(orch.inflight(), None);
        assert_eq!(orch.calls_today(w.day), 0);
    }

    /// 站长层「搭车」时靠 `skip_interval` 记掉自己的间隔：
    /// 它不该扣预算，也不该一直到期把骑手层饿死。
    #[test]
    fn a_skipped_layer_does_not_starve_the_next_one() {
        let mut w = world();
        w.day = 1;
        w.sim_minute = 0;
        let mut orch = orchestrated(96);

        // Director 刚调过、Station 还没调过 → 轮到 Station
        assert!(orch.begin(AiLayer::Director, &w));
        orch.finish(AiLayer::Director);
        assert_eq!(orch.next_due(&w), Some(AiLayer::Station));

        // 站长搭骑手层的车：记掉站长的间隔，不占坑不扣额度
        orch.skip_interval(AiLayer::Station, &w);
        assert_eq!(orch.calls_today(w.day), 1, "跳过不算调用");
        assert_eq!(orch.inflight(), None, "跳过不占并发");
        assert!(
            !orch.layer_due(AiLayer::Station, &w),
            "站长这一轮已经记掉了"
        );

        // 于是紧接着就轮到骑手层，而不是被站长堵住
        assert_eq!(orch.next_due(&w), Some(AiLayer::Rider));

        // 20 分钟后站长又该记一轮
        w.sim_minute = 20;
        assert!(orch.layer_due(AiLayer::Station, &w));
    }

    #[test]
    fn layer_keys_round_trip() {
        for l in AiLayer::ALL {
            assert_eq!(AiLayer::from_key(l.key()), Some(l));
        }
        assert_eq!(AiLayer::from_key("nonsense"), None);
    }

    // ---- 问题驱动调度 ----

    #[test]
    fn a_stable_world_keeps_the_ai_silent() {
        let w = world();
        let orch = orchestrated(96);
        // 没有任何机会：即便所有层都「到点」，也不该调。
        assert_eq!(orch.next_due(&w), Some(AiLayer::Director), "旧口径仍到点");
        assert_eq!(
            orch.next_due_opportunistic(&w, 0),
            None,
            "世界稳定、没有问题 → AI 必须安静"
        );
    }

    #[test]
    fn an_opportunity_wakes_only_its_own_layer() {
        let w = world();
        let mut orch = orchestrated(96);
        orch.submit_opportunity(Opportunity::new(
            OpportunityReason::RiderDispatchDilemma,
            "大厅",
            0,
            30,
        ));
        assert_eq!(
            orch.next_due_opportunistic(&w, 5),
            Some(AiLayer::Rider),
            "只有骑手层有真实问题 → 只叫醒骑手层"
        );
        // 消费掉之后又恢复安静。
        let taken = orch.take_opportunity(AiLayer::Rider, &w, 5);
        assert_eq!(
            taken.map(|o| o.reason),
            Some(OpportunityReason::RiderDispatchDilemma)
        );
        assert_eq!(orch.next_due_opportunistic(&w, 5), None);
    }

    #[test]
    fn higher_priority_opportunity_wins_across_layers() {
        let w = world();
        let mut orch = orchestrated(96);
        // 导演层供需失衡 vs 骑手层派单权衡：导演优先级更高。
        orch.submit_opportunity(Opportunity::new(
            OpportunityReason::RiderDispatchDilemma,
            "大厅",
            0,
            30,
        ));
        orch.submit_opportunity(Opportunity::new(
            OpportunityReason::DirectorSupplyDemand,
            "world",
            0,
            30,
        ));
        assert_eq!(orch.next_due_opportunistic(&w, 5), Some(AiLayer::Director));
    }

    #[test]
    fn opportunity_gate_off_falls_back_to_plain_interval() {
        let w = world();
        let mut orch = orchestrated(96);
        orch.set_opportunity_gate(false);
        assert_eq!(
            orch.next_due_opportunistic(&w, 0),
            Some(AiLayer::Director),
            "门禁关掉时退回旧的纯到点逻辑"
        );
    }

    #[test]
    fn long_running_observation_never_grows_without_bound() {
        let mut orch = orchestrated(96);
        // 反复观察同一个问题 500 次：机会票据始终只有一张，不会积累成调用风暴。
        for min in 0..500u64 {
            orch.submit_opportunity(Opportunity::new(
                OpportunityReason::RiderDispatchDilemma,
                "dispatch",
                min,
                30,
            ));
            orch.expire_opportunities(min);
        }
        assert_eq!(orch.opportunities().len(), 1);
        assert_eq!(orch.calls_today(0), 0, "光是观察不该消耗任何预算");
    }
}
