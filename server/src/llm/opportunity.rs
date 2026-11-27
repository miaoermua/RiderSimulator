//! 问题驱动决策机会（动态世界架构 · 第二阶段）。
//!
//! 本地仿真先观察世界有没有真实问题，才登记机会。模型只能对这些机会提出
//! 可校验的建议，不能直接改世界。请求治理仍由 [`AiOrchestrator`] 统一负责。
//!
//! ```text
//! submit → ready → take → inflight → finish(精确 opportunity_id) → finished
//!                                  ↘ abandon(请求没发出去) → ready / 有限退避
//! ```
//!
//! NoOp、Applied、Cancelled 在状态指纹不变时不会再次询问；失败类结局按
//! [`MAX_OPPORTUNITY_ATTEMPTS`] 有限重试。指纹变化才重置失败次数。

use std::collections::HashMap;

use crate::llm::AiLayer;

/// 同一机会最多处理几次（含首次请求与 prepare/begin 失败）。
pub const MAX_OPPORTUNITY_ATTEMPTS: u8 = 3;
/// 已结束机会的抑制表容量；超过后淘汰最早结束的记录。
pub const MAX_FINISHED_OPPORTUNITIES: usize = 256;

/// 触发原因。每个变体都是本地可观察的问题，不是「到点了」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpportunityReason {
    /// 大厅有单且有空闲骑手，存在接/拒/等权衡。
    RiderDispatchDilemma,
    /// 骑手策略覆盖快到期，需要决定是否续。
    RiderPolicyExpiring,
    /// 世界导演：供需持续失衡。
    DirectorSupplyDemand,
    /// 世界导演：世界长时间没有变化。
    DirectorStagnation,
    /// 世界导演：天气剧本即将切换。
    DirectorWeatherShift,
}

impl OpportunityReason {
    pub fn key(self) -> &'static str {
        match self {
            Self::RiderDispatchDilemma => "rider_dispatch",
            Self::RiderPolicyExpiring => "rider_policy",
            Self::DirectorSupplyDemand => "director_supply_demand",
            Self::DirectorStagnation => "director_stagnation",
            Self::DirectorWeatherShift => "director_weather",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RiderDispatchDilemma => "有待单与空闲骑手，值得权衡接单",
            Self::RiderPolicyExpiring => "骑手策略即将到期",
            Self::DirectorSupplyDemand => "供需持续失衡",
            Self::DirectorStagnation => "世界长时间缺少变化",
            Self::DirectorWeatherShift => "天气即将切换",
        }
    }

    pub fn layer(self) -> AiLayer {
        match self {
            Self::RiderDispatchDilemma | Self::RiderPolicyExpiring => AiLayer::Rider,
            Self::DirectorSupplyDemand | Self::DirectorStagnation | Self::DirectorWeatherShift => {
                AiLayer::Director
            }
        }
    }

    fn base_priority(self) -> u8 {
        match self {
            Self::DirectorSupplyDemand => 5,
            Self::RiderDispatchDilemma => 4,
            Self::DirectorWeatherShift => 2,
            Self::DirectorStagnation | Self::RiderPolicyExpiring => 1,
        }
    }
}

/// 一张决策机会票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opportunity {
    /// 稳定 id。结果必须按它精确结束，不能按「最后一张」猜测。
    pub id: u64,
    pub reason: OpportunityReason,
    pub layer: AiLayer,
    pub subject: String,
    /// 优先级越大越急；重复观察合并时 +1，封顶 10。
    pub priority: u8,
    pub created_min: u64,
    pub expires_min: u64,
    /// 最早可被取走的时刻；prepare/begin 失败后退避用。
    pub ready_min: u64,
    /// 触发时的实质状态指纹；时钟推进本身不算状态变化。
    pub fingerprint: u64,
    /// 控制台可读的短摘要，不含完整 prompt 或 Key。
    pub context: String,
    /// 请求未启动就放弃的次数，也受总尝试上限约束。
    pub abandon_count: u8,
}

impl Opportunity {
    pub fn new(
        reason: OpportunityReason,
        subject: impl Into<String>,
        now_min: u64,
        ttl_min: u32,
    ) -> Self {
        Self {
            id: 0,
            reason,
            layer: reason.layer(),
            subject: subject.into(),
            priority: reason.base_priority(),
            created_min: now_min,
            expires_min: now_min.saturating_add(ttl_min as u64),
            ready_min: now_min,
            fingerprint: 0,
            context: String::new(),
            abandon_count: 0,
        }
    }

    pub fn with_layer(mut self, layer: AiLayer) -> Self {
        self.layer = layer;
        self
    }

    pub fn with_context(mut self, ctx: impl Into<String>) -> Self {
        self.context = ctx.into();
        self
    }

    pub fn with_fingerprint(mut self, fp: u64) -> Self {
        self.fingerprint = fp;
        self
    }

    pub fn dedupe_key(&self) -> (OpportunityReason, &str) {
        (self.reason, self.subject.as_str())
    }

    pub fn is_expired(&self, now_min: u64) -> bool {
        now_min >= self.expires_min
    }
}

/// 一次机会处理的最终结局。请求成功不等于决策被执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpportunityVerdict {
    /// 模型明确无需干预，或校验后没有任何可执行意图。
    NoOp,
    /// 至少一个建议通过本地规则并真实执行。
    Applied,
    /// 网络、429、Provider 等请求层失败。
    RequestFailed,
    /// 请求超过 deadline，被本地 watchdog 终止。
    TimedOut,
    /// 人工关闭、改配置等主动取消。
    Cancelled,
    /// JSON/协议非法，或建议通过校验但本地执行失败。
    ExecutionFailed,
}

impl OpportunityVerdict {
    pub fn key(self) -> &'static str {
        match self {
            Self::NoOp => "no_op",
            Self::Applied => "applied",
            Self::RequestFailed => "request_failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::ExecutionFailed => "execution_failed",
        }
    }

    fn retryable(self) -> bool {
        matches!(
            self,
            Self::RequestFailed | Self::TimedOut | Self::ExecutionFailed
        )
    }
}

#[derive(Debug, Clone)]
struct FinishedRecord {
    fingerprint: u64,
    verdict: OpportunityVerdict,
    attempts: u8,
    retry_at_min: u64,
    finished_min: u64,
}

/// 有界机会板。全局单飞，因此同一时刻只有一张 inflight。
#[derive(Debug, Clone)]
pub struct OpportunityBoard {
    items: Vec<Opportunity>,
    capacity: usize,
    next_id: u64,
    inflight: Option<Opportunity>,
    finished: HashMap<(OpportunityReason, String), FinishedRecord>,
    coalesced: u64,
    expired: u64,
    cancelled: u64,
    suppressed: u64,
}

impl Default for OpportunityBoard {
    fn default() -> Self {
        Self::new(32)
    }
}

impl OpportunityBoard {
    pub fn new(capacity: usize) -> Self {
        Self {
            items: Vec::new(),
            capacity: capacity.max(1),
            next_id: 1,
            inflight: None,
            finished: HashMap::new(),
            coalesced: 0,
            expired: 0,
            cancelled: 0,
            suppressed: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.inflight.is_none()
    }

    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }
    pub fn expired_count(&self) -> u64 {
        self.expired
    }
    pub fn cancelled_count(&self) -> u64 {
        self.cancelled
    }
    pub fn suppressed_count(&self) -> u64 {
        self.suppressed
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.inflight = None;
        self.finished.clear();
    }

    /// 提交机会。`false` = 合并、退避或抑制。
    pub fn submit(&mut self, mut opp: Opportunity) -> bool {
        let key = opp.dedupe_key();
        let now = opp.created_min;
        if let Some(rec) = self.finished.get(&(key.0, key.1.to_string())) {
            if rec.fingerprint != opp.fingerprint {
                // 实质状态变化：旧结局与失败次数都不再约束新问题。
                self.finished.remove(&(key.0, key.1.to_string()));
            } else if !rec.verdict.retryable()
                || rec.attempts >= MAX_OPPORTUNITY_ATTEMPTS
                || now < rec.retry_at_min
            {
                self.suppressed += 1;
                return false;
            }
            // 失败次数已到退避时间：保留旧 record，finish 时继续累计。
        }
        if let Some(existing) = self.items.iter_mut().find(|o| o.dedupe_key() == key) {
            self.coalesced += 1;
            existing.priority = existing.priority.saturating_add(1).min(10);
            existing.expires_min = existing.expires_min.max(opp.expires_min);
            existing.ready_min = existing.ready_min.min(opp.ready_min);
            existing.fingerprint = opp.fingerprint;
            if !opp.context.is_empty() {
                existing.context = opp.context;
            }
            return false;
        }
        if self.items.len() >= self.capacity {
            let victim = self
                .items
                .iter()
                .enumerate()
                .min_by_key(|(_, o)| (o.priority, o.expires_min))
                .map(|(i, _)| i);
            if let Some(i) = victim {
                self.items.remove(i);
            }
        }
        opp.id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.items.push(opp);
        true
    }

    pub fn expire(&mut self, now_min: u64) -> usize {
        let before = self.items.len();
        self.items.retain(|o| !o.is_expired(now_min));
        let n = before - self.items.len();
        self.expired += n as u64;
        n
    }

    /// 问题消失：同时清掉旧抑制记录，下次再次出现才算新状态。
    pub fn cancel(&mut self, reason: OpportunityReason, subject: &str) -> bool {
        let key = (reason, subject.to_string());
        let removed = self
            .items
            .iter()
            .position(|o| o.dedupe_key() == (reason, subject));
        if let Some(i) = removed {
            self.items.remove(i);
            self.cancelled += 1;
        }
        self.finished.remove(&key);
        removed.is_some()
    }

    pub fn has_ready(
        &self,
        layer: AiLayer,
        min_interval_min: u32,
        since_min: u32,
        now_min: u64,
    ) -> bool {
        if self.inflight.is_some() || since_min < min_interval_min {
            return false;
        }
        self.items
            .iter()
            .any(|o| o.layer == layer && !o.is_expired(now_min) && now_min >= o.ready_min)
    }

    pub fn take_ready(
        &mut self,
        layer: AiLayer,
        min_interval_min: u32,
        since_min: u32,
        now_min: u64,
    ) -> Option<Opportunity> {
        if self.inflight.is_some() || since_min < min_interval_min {
            return None;
        }
        let idx = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, o)| o.layer == layer && !o.is_expired(now_min) && now_min >= o.ready_min)
            .max_by_key(|(_, o)| (o.priority, std::cmp::Reverse(o.created_min)))
            .map(|(i, _)| i)?;
        let opp = self.items.remove(idx);
        self.inflight = Some(opp.clone());
        Some(opp)
    }

    pub fn inflight_id(&self) -> Option<u64> {
        self.inflight.as_ref().map(|o| o.id)
    }

    /// 按精确 id 结束机会。id 不匹配时不动任何状态。
    pub fn finish(
        &mut self,
        opportunity_id: u64,
        verdict: OpportunityVerdict,
        now: u64,
    ) -> Option<u64> {
        if self.inflight.as_ref().map(|o| o.id) != Some(opportunity_id) {
            return None;
        }
        let opp = self.inflight.take()?;
        let key = (opp.reason, opp.subject.clone());
        let previous = self
            .finished
            .get(&key)
            .filter(|r| r.fingerprint == opp.fingerprint)
            .map(|r| r.attempts)
            .unwrap_or(0);
        let attempts = previous.saturating_add(1).min(MAX_OPPORTUNITY_ATTEMPTS);
        let retry_at_min = if verdict.retryable() && attempts < MAX_OPPORTUNITY_ATTEMPTS {
            now.saturating_add(retry_backoff_min(attempts))
        } else {
            u64::MAX
        };
        if self.finished.len() >= MAX_FINISHED_OPPORTUNITIES && !self.finished.contains_key(&key) {
            if let Some(oldest) = self
                .finished
                .iter()
                .min_by_key(|(_, r)| r.finished_min)
                .map(|(k, _)| k.clone())
            {
                self.finished.remove(&oldest);
            }
        }
        self.finished.insert(
            key,
            FinishedRecord {
                fingerprint: opp.fingerprint,
                verdict,
                attempts,
                retry_at_min,
                finished_min: now,
            },
        );
        Some(opp.id)
    }

    /// 请求没真正启动：按 id 归还并退避；次数耗尽后转 ExecutionFailed 抑制。
    pub fn abandon(&mut self, opportunity_id: u64, now: u64) -> Option<u64> {
        if self.inflight.as_ref().map(|o| o.id) != Some(opportunity_id) {
            return None;
        }
        let mut opp = self.inflight.take()?;
        let id = opp.id;
        opp.abandon_count = opp.abandon_count.saturating_add(1);
        let key = (opp.reason, opp.subject.clone());
        let previous = self
            .finished
            .get(&key)
            .filter(|r| r.fingerprint == opp.fingerprint)
            .map(|r| r.attempts)
            .unwrap_or(0);
        let attempts = opp
            .abandon_count
            .max(previous.saturating_add(1))
            .min(MAX_OPPORTUNITY_ATTEMPTS);
        if attempts >= MAX_OPPORTUNITY_ATTEMPTS {
            self.finished.insert(
                key,
                FinishedRecord {
                    fingerprint: opp.fingerprint,
                    verdict: OpportunityVerdict::ExecutionFailed,
                    attempts,
                    retry_at_min: u64::MAX,
                    finished_min: now,
                },
            );
        } else {
            opp.ready_min = now.saturating_add(retry_backoff_min(attempts));
            self.items.push(opp);
        }
        Some(id)
    }

    pub fn snapshot(&self) -> Vec<serde_json::Value> {
        let mut items: Vec<&Opportunity> = self.items.iter().collect();
        if let Some(o) = &self.inflight {
            items.push(o);
        }
        items.sort_by_key(|o| std::cmp::Reverse(o.priority));
        items
            .into_iter()
            .map(|o| {
                serde_json::json!({
                    "id": o.id,
                    "reason": o.reason.key(),
                    "label": o.reason.label(),
                    "layer": o.layer.key(),
                    "subject": o.subject,
                    "priority": o.priority,
                    "created_min": o.created_min,
                    "expires_min": o.expires_min,
                    "ready_min": o.ready_min,
                    "fingerprint": format!("{:016x}", o.fingerprint),
                    "attempts": o.abandon_count,
                    "context": o.context,
                    "state": if self.inflight.as_ref().is_some_and(|x| x.id == o.id) { "inflight" } else { "ready" },
                })
            })
            .collect()
    }
}

/// 失败退避：2、5 分钟；第三次失败后不再自动重试。
fn retry_backoff_min(attempts: u8) -> u64 {
    match attempts {
        1 => 2,
        2 => 5,
        _ => u64::MAX,
    }
}

/// 对可序列化状态做确定性 FNV-1a。调用方须先剔除纯时钟字段。
pub fn stable_fingerprint<T: serde::Serialize>(state: &T) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes = serde_json::to_vec(state).unwrap_or_default();
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opp(reason: OpportunityReason, subject: &str, now: u64, fp: u64) -> Opportunity {
        Opportunity::new(reason, subject, now, 30).with_fingerprint(fp)
    }

    #[test]
    fn submitting_the_same_problem_coalesces_instead_of_growing() {
        let mut b = OpportunityBoard::new(8);
        assert!(b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            10,
            1
        )));
        assert!(!b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            12,
            1
        )));
        assert_eq!(b.len(), 1);
        assert_eq!(b.coalesced(), 1);
    }

    #[test]
    fn no_op_with_unchanged_state_is_suppressed_indefinitely() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            10,
            100,
        ));
        let taken = b.take_ready(AiLayer::Rider, 0, 999, 10).unwrap();
        assert_eq!(
            b.finish(taken.id, OpportunityVerdict::NoOp, 10),
            Some(taken.id)
        );
        for now in [20, 70, 1_000, 100_000] {
            assert!(!b.submit(opp(
                OpportunityReason::RiderDispatchDilemma,
                "dispatch",
                now,
                100
            )));
        }
        assert_eq!(b.suppressed_count(), 4);
    }

    #[test]
    fn applied_with_unchanged_state_is_suppressed_indefinitely() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::DirectorSupplyDemand,
            "world",
            10,
            100,
        ));
        let taken = b.take_ready(AiLayer::Director, 0, 999, 10).unwrap();
        b.finish(taken.id, OpportunityVerdict::Applied, 10);
        assert!(!b.submit(opp(
            OpportunityReason::DirectorSupplyDemand,
            "world",
            10_000,
            100
        )));
    }

    #[test]
    fn state_change_rearms_a_terminal_opportunity() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::DirectorSupplyDemand,
            "world",
            10,
            100,
        ));
        let taken = b.take_ready(AiLayer::Director, 0, 999, 10).unwrap();
        b.finish(taken.id, OpportunityVerdict::NoOp, 10);
        assert!(b.submit(opp(
            OpportunityReason::DirectorSupplyDemand,
            "world",
            20,
            101
        )));
    }

    #[test]
    fn failures_retry_only_a_bounded_number_of_times() {
        let mut b = OpportunityBoard::new(8);
        for expected_attempt in 1..=MAX_OPPORTUNITY_ATTEMPTS {
            let now = match expected_attempt {
                1 => 10,
                2 => 12,
                _ => 17,
            };
            assert!(b.submit(opp(
                OpportunityReason::RiderDispatchDilemma,
                "dispatch",
                now,
                100
            )));
            let taken = b.take_ready(AiLayer::Rider, 0, 999, now).unwrap();
            b.finish(taken.id, OpportunityVerdict::RequestFailed, now);
        }
        assert!(!b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            100,
            100
        )));
        assert!(b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            100,
            101
        )));
    }

    #[test]
    fn timeout_and_execution_failure_are_distinct_terminal_outcomes() {
        let mut b = OpportunityBoard::new(8);
        for (i, verdict) in [
            OpportunityVerdict::TimedOut,
            OpportunityVerdict::ExecutionFailed,
        ]
        .into_iter()
        .enumerate()
        {
            let subject = format!("s{i}");
            b.submit(opp(OpportunityReason::DirectorSupplyDemand, &subject, 0, 1));
            let taken = b.take_ready(AiLayer::Director, 0, 999, 0).unwrap();
            b.finish(taken.id, verdict, 0);
            let rec = b
                .finished
                .get(&(OpportunityReason::DirectorSupplyDemand, subject))
                .unwrap();
            assert_eq!(rec.verdict, verdict);
        }
    }

    #[test]
    fn cancellation_does_not_auto_retry_the_same_state() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            0,
            1,
        ));
        let taken = b.take_ready(AiLayer::Rider, 0, 999, 0).unwrap();
        b.finish(taken.id, OpportunityVerdict::Cancelled, 0);
        assert!(!b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            100,
            1
        )));
    }

    #[test]
    fn abandon_returns_the_exact_opportunity_with_backoff() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            10,
            100,
        ));
        let taken = b.take_ready(AiLayer::Rider, 0, 999, 10).unwrap();
        assert_eq!(b.abandon(taken.id, 10), Some(taken.id));
        assert_eq!(b.inflight_id(), None);
        assert_eq!(b.len(), 1);
        assert!(!b.has_ready(AiLayer::Rider, 0, 999, 11));
        assert!(b.has_ready(AiLayer::Rider, 0, 999, 12));
    }

    #[test]
    fn repeated_abandon_is_bounded() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            0,
            1,
        ));
        for now in [0, 2, 7] {
            let taken = b.take_ready(AiLayer::Rider, 0, 999, now).unwrap();
            b.abandon(taken.id, now);
        }
        assert!(b.is_empty());
        assert!(!b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            100,
            1
        )));
    }

    #[test]
    fn expired_opportunities_are_dropped() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(OpportunityReason::DirectorStagnation, "world", 0, 0));
        assert!(b.has_ready(AiLayer::Director, 0, 999, 10));
        assert_eq!(b.expire(30), 1);
        assert!(b.is_empty());
    }

    #[test]
    fn cooldown_degrades_from_trigger_to_gate() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(
            OpportunityReason::RiderDispatchDilemma,
            "dispatch",
            0,
            1,
        ));
        assert!(!b.has_ready(AiLayer::Rider, 8, 5, 10));
        assert!(b.has_ready(AiLayer::Rider, 8, 8, 10));
        let taken = b.take_ready(AiLayer::Rider, 8, 8, 10).unwrap();
        assert_eq!(b.inflight_id(), Some(taken.id));
    }

    #[test]
    fn capacity_is_bounded_and_lowest_priority_is_evicted() {
        let mut b = OpportunityBoard::new(2);
        b.submit(opp(OpportunityReason::DirectorStagnation, "low", 0, 1));
        b.submit(opp(OpportunityReason::RiderDispatchDilemma, "high", 0, 1));
        b.submit(opp(OpportunityReason::DirectorWeatherShift, "mid", 0, 1));
        assert_eq!(b.len(), 2);
        assert!(!b.snapshot().iter().any(|v| v["subject"] == "low"));
    }

    #[test]
    fn a_wrong_id_cannot_finish_or_abandon_another_opportunity() {
        let mut b = OpportunityBoard::new(8);
        b.submit(opp(OpportunityReason::RiderDispatchDilemma, "a", 0, 1));
        let taken = b.take_ready(AiLayer::Rider, 0, 999, 0).unwrap();
        let wrong = taken.id + 1000;
        assert_eq!(b.finish(wrong, OpportunityVerdict::NoOp, 1), None);
        assert_eq!(b.abandon(wrong, 1), None);
        assert_eq!(b.inflight_id(), Some(taken.id));
        assert_eq!(
            b.finish(taken.id, OpportunityVerdict::NoOp, 1),
            Some(taken.id)
        );
    }

    #[test]
    fn finished_table_is_bounded() {
        let mut b = OpportunityBoard::new(8);
        for i in 0..MAX_FINISHED_OPPORTUNITIES + 10 {
            let subject = format!("s{i}");
            b.submit(opp(OpportunityReason::DirectorSupplyDemand, &subject, 0, 1));
            let taken = b.take_ready(AiLayer::Director, 0, 999, 0).unwrap();
            b.finish(taken.id, OpportunityVerdict::NoOp, i as u64);
        }
        assert_eq!(b.finished.len(), MAX_FINISHED_OPPORTUNITIES);
    }
}
