//! 派单与骑手动作。**抢单在这里保证原子性。**
//!
//! 所有入口都要求 `&mut World`。因为整个模拟跑在一个串行的 tokio 任务里，
//! 天然互斥，**不需要分布式锁**。验收标准：10 个客户端同时抢 1 单，成功者恰好 1 个。

use rand::RngExt;
use serde::Serialize;

use super::{
    OrderId, RiderId,
    ai::{self, Assignment},
    config::{PEAK_PREP_FACTOR, STORM_PREP_FACTOR, SimConfig},
    dispatch, economy,
    event::{DecisionSource, SimEvent},
    geo::{LatLng, haversine_m},
    order::{AssignMode, OrderStatus, OrderTier},
    rider::{EpisodeKind, HeldOrder, Phase, Rider, RiderEpisode, RiderKind, SpeedMode},
    route::{LegKind, RouteLeg, RouteTask},
    world::World,
};

/// 抢单 / 动作失败的原因。协议里是**固定字符串枚举**，中文会改，枚举不会改。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ClaimError {
    OrderNotFound,
    RiderNotFound,
    AlreadyClaimed,
    OrderExpired,
    RiderOffline,
    RiderFrozen,
    RiderInjured,
    RatingTooLow,
    /// 手上**还没送完**的单量已经到上限（背单容量）。
    HeldLimitReached,
    /// 当天**已完成**的单量已经到上限（`cfg.max_orders_per_day`）。
    ///
    /// 与 [`HeldLimitReached`] 分开：两者在界面上要给的提示完全不同——
    /// 容量不足是「送完手上的再来」，每日上限是「今天不能接了」。
    /// 共用同一个码时客户端没法区分，只能含糊地说「手上的单太多了」。
    DailyLimitReached,
    BackOrderDisabled,
    BackOrderDetourTooLong,
    WrongPhase,
    NotAssignedToYou,
    FeatureDisabled,
    /// 人还没走到，就想点到店 / 到顾客。控制端开了「允许真人违规操作」才放行。
    OffsiteOp,
    /// 今日拒单额度已用完——指派单拒不掉了，只能送。
    RejectLimitReached,
    /// 这是一张强制派单，本来就没有「拒绝」这个动作。
    AssignForced,
    /// 今天已经被强制下线（拒单额度用尽），不能再自己上线。
    ForcedOffline,
    /// 世界不在实时档。真人骑手的时间必须和现实对齐（秒级出餐、真实距离），
    /// 模拟加速档只跑 AI——真人此时不能接入。
    RealtimeOnly,
    /// 订单取货点超出了骑手的派单范围（半径由后台配置，见 `sim::dispatch`）。
    ///
    /// 单独一个码而不是并入 `NotAssignedToYou`：大厅里根本不该出现的单，
    /// 客户端却发来了 claim——这要么是界面没刷新，要么是有人在绕过界面调接口，
    /// 两种情况的排查方向完全不同，日志里必须能分开。
    OutOfRange,
    /// 订单还在压单期，尚未进大厅。
    ///
    /// 与 `OutOfRange` 分开：范围外是"这单不归你这一片"，
    /// 压单是"这单还没上市"。对骑手而言两者都是看不见，
    /// 但排查时（尤其是有人绕过界面直接调接口）必须能区分。
    Held,
    /// 改派的目标就是这单现在的持有人——那不是改派。
    ///
    /// 单独给一个码是为了文案：`ALREADY_CLAIMED`（"订单已被抢走"）用在改派上，
    /// 会让操作者以为单被别人截了，而真相是他自己选错了人。
    SameRider,
}

impl ClaimError {
    /// 协议里的**固定字符串错误码**（技术设计 §4.1）。
    ///
    /// 中文文案随时会改，错误码不能改——客户端靠它做分支。
    /// 这里手写一遍是为了让 net 层不必把 `ClaimError` 序列化成 JSON 再取字符串；
    /// `code_matches_serde_representation` 测试保证两者永不漂移。
    pub fn code(self) -> &'static str {
        match self {
            ClaimError::OrderNotFound => "ORDER_NOT_FOUND",
            ClaimError::RiderNotFound => "RIDER_NOT_FOUND",
            ClaimError::AlreadyClaimed => "ALREADY_CLAIMED",
            ClaimError::OrderExpired => "ORDER_EXPIRED",
            ClaimError::RiderOffline => "RIDER_OFFLINE",
            ClaimError::RiderFrozen => "RIDER_FROZEN",
            ClaimError::RiderInjured => "RIDER_INJURED",
            ClaimError::RatingTooLow => "RATING_TOO_LOW",
            ClaimError::HeldLimitReached => "HELD_LIMIT_REACHED",
            ClaimError::DailyLimitReached => "DAILY_LIMIT_REACHED",
            ClaimError::BackOrderDisabled => "BACK_ORDER_DISABLED",
            ClaimError::BackOrderDetourTooLong => "BACK_ORDER_DETOUR_TOO_LONG",
            ClaimError::WrongPhase => "WRONG_PHASE",
            ClaimError::NotAssignedToYou => "NOT_ASSIGNED_TO_YOU",
            ClaimError::FeatureDisabled => "FEATURE_DISABLED",
            ClaimError::OffsiteOp => "OFFSITE_OP",
            ClaimError::RejectLimitReached => "REJECT_LIMIT_REACHED",
            ClaimError::AssignForced => "ASSIGN_FORCED",
            ClaimError::ForcedOffline => "FORCED_OFFLINE",
            ClaimError::RealtimeOnly => "REALTIME_ONLY",
            ClaimError::SameRider => "SAME_RIDER",
            ClaimError::OutOfRange => "OUT_OF_RANGE",
            ClaimError::Held => "ORDER_HELD",
        }
    }

    /// 给用户看的中文说明。
    pub fn message(self) -> &'static str {
        match self {
            ClaimError::OrderNotFound => "订单不存在",
            ClaimError::RiderNotFound => "骑手不存在",
            ClaimError::AlreadyClaimed => "订单已被抢走",
            ClaimError::OrderExpired => "订单已过期",
            ClaimError::RiderOffline => "你还没上线",
            ClaimError::RiderFrozen => "账号被冻结中",
            ClaimError::RiderInjured => "受伤停工中",
            ClaimError::RatingTooLow => "评分不足，接不了这一档的单",
            ClaimError::HeldLimitReached => "手持单已达上限",
            ClaimError::DailyLimitReached => "今日接单已达上限",
            ClaimError::BackOrderDisabled => "控制端关闭了背单",
            ClaimError::BackOrderDetourTooLong => "绕路太远，不划算",
            ClaimError::WrongPhase => "当前状态不允许这个操作",
            ClaimError::NotAssignedToYou => "这不是你的单",
            ClaimError::FeatureDisabled => "该功能未开启",
            ClaimError::OffsiteOp => "还没到位置——控制端没开「允许真人违规操作」",
            ClaimError::RejectLimitReached => "你今天拒绝已超出上限",
            ClaimError::AssignForced => "强制派单不能拒绝",
            ClaimError::ForcedOffline => "今天已被强制下线，明天再来",
            ClaimError::RealtimeOnly => "当前是模拟档，真人骑手只能在实时档上线",
            ClaimError::SameRider => "这单已经在该骑手手上了",
            ClaimError::OutOfRange => "超出派单范围",
            ClaimError::Held => "订单还在压单期，稍后才会进大厅",
        }
    }
}

/// 骑手能不能接这个单（只读检查）。
///
/// 这是「骑手主动要一张新单」的公共闸门，调用方只有两个：大厅抢单
/// [`try_claim`] 与顺路背单 [`claim_extra`]（后者在自己查过一遍容量之后还会
/// 再调一次，兜住「手上没单、直接走普通抢单」那条分支）。
/// 人工调度（[`assign_forced`] / [`reassign`]）不走这里——它们的放行规则不同，
/// 各自在函数内单独判定。
pub fn check_claimable(
    world: &World,
    order_id: OrderId,
    rider_id: RiderId,
) -> Result<(), ClaimError> {
    let order = world.order(order_id).ok_or(ClaimError::OrderNotFound)?;
    let rider = world.rider(rider_id).ok_or(ClaimError::RiderNotFound)?;
    let now = world.elapsed_min;

    match order.status {
        OrderStatus::Pending => {}
        OrderStatus::Expired => return Err(ClaimError::OrderExpired),
        _ => return Err(ClaimError::AlreadyClaimed),
    }
    // 压单期的单，就算知道 id 也不许接——大厅里没有它，接口也得挡。
    if order.is_held(now) {
        return Err(ClaimError::Held);
    }
    if now > order.claim_deadline_min {
        return Err(ClaimError::OrderExpired);
    }
    if !rider.online {
        return Err(ClaimError::RiderOffline);
    }
    if rider.is_frozen(now) {
        return Err(ClaimError::RiderFrozen);
    }
    if rider.is_injured(now) {
        return Err(ClaimError::RiderInjured);
    }
    if !economy::can_claim_tier(&world.cfg, rider.rating, order.tier) {
        return Err(ClaimError::RatingTooLow);
    }
    // 「背不动了」有两个互不相干的理由，错码也分开——客户端要给的提示不同：
    // - `reached_daily_cap` 数的是当天**已完成**的单量（`rider.rs:701`）；
    // - 手持量比的是手上**还没送完**的单量与当前有效背单上限。
    //   后者曾经只在 `assign_forced` / `reassign` / `claim_extra` / `rescue_nearest`
    //   和 AI 那两条通道里查，大厅抢单漏了——满员骑手能从大厅再抢一单，
    //   `cap = 0`（只把手上的送完）的人也照样能抢。
    //
    // 每日上限先判：它更硬，骑手今天不管送完多少都不能再接。
    if rider.reached_daily_cap(&world.cfg) {
        return Err(ClaimError::DailyLimitReached);
    }
    // 复用 `effective_max_held`：策略覆盖（`cap_override`，含 0）与配置硬上限
    // 取小已在那里算好。`held.len() >= 上限` 就拒，所以上限为 0 时即使手上
    // 一单没有也接不了新单——这正是 `cap = 0` 的语义。
    // 放在距离判定之前：前面几条都是读内存字段，这里也是。
    if rider.held.len() as u32 >= rider.effective_max_held(&world.cfg) {
        return Err(ClaimError::HeldLimitReached);
    }
    // 距离放在最后：前面五条都是读内存字段，这里要算一次 haversine。
    // 廉价判断先挡掉绝大多数请求，贵的留到最后。
    //
    // 这一道不是"重复校验"——大厅过滤只保证**列表里没有**，
    // 接口本身必须自己挡，否则改个客户端就能接全国的单。
    if !dispatch::order_in_range(rider, order, world.cfg.dispatch_radius_km, world.wall_ms) {
        return Err(ClaimError::OutOfRange);
    }
    Ok(())
}

/// **抢单（原子）**。多个客户端并发调用时，只有第一个能成功。
pub fn try_claim(
    world: &mut World,
    order_id: OrderId,
    rider_id: RiderId,
) -> Result<Assignment, ClaimError> {
    check_claimable(world, order_id, rider_id)?;
    let assignment = ai::evaluate(world, rider_id, order_id).ok_or(ClaimError::OrderNotFound)?;
    attach(world, &assignment);
    Ok(assignment)
}

/// 控制端派单：无视评分门槛与抢单窗口，但骑手端仍要确认。
///
/// `mode` 决定骑手能不能拒：`offer` 可拒（吃当日额度），`forced` 只能同意。
/// 被强制下线的人只剩「平台硬塞」这一条路：即使控制端选了指派单，也会被
/// 纠正成 `forced`，否则「额度用完」这个惩罚在他那里等于不存在。
pub fn assign_forced(
    world: &mut World,
    order_id: OrderId,
    rider_id: RiderId,
    mode: AssignMode,
) -> Result<Assignment, ClaimError> {
    let order = world.order(order_id).ok_or(ClaimError::OrderNotFound)?;
    let rider = world.rider(rider_id).ok_or(ClaimError::RiderNotFound)?;
    let now = world.elapsed_min;
    let mode = if rider.forced_offline {
        AssignMode::Forced
    } else {
        mode
    };

    if order.status != OrderStatus::Pending && order.status != OrderStatus::Expired {
        return Err(ClaimError::AlreadyClaimed);
    }
    // 下线的人一般不该接单；唯一例外是被强制下线后平台继续塞的强制单
    // （他本人不能上线，但手上的活照跑）。
    if !rider.online && !(rider.forced_offline && mode == AssignMode::Forced) {
        return Err(ClaimError::RiderOffline);
    }
    if rider.is_injured(now) {
        return Err(ClaimError::RiderInjured);
    }
    if rider.held.len() as u32 >= rider.effective_max_held(&world.cfg) {
        return Err(ClaimError::HeldLimitReached);
    }

    // 同一骑手身上只留一个「待确认」标记。之前那张要是还挂着派单方式，
    // 先把它当成「默认接下」收干净，否则它再也没有机会被确认。
    let stale = rider.assign_pending.filter(|&p| p != order_id);
    if let Some(o) = stale.and_then(|prev| world.order_mut(prev)) {
        o.assign_mode = None;
    }

    let mut assignment =
        ai::evaluate(world, rider_id, order_id).ok_or(ClaimError::OrderNotFound)?;
    assignment.source = DecisionSource::Manual;
    assignment.reason = match mode {
        AssignMode::Offer => "控制端指派单",
        AssignMode::Forced => "控制端强制派单",
    }
    .to_string();
    attach(world, &assignment);
    if let Some(o) = world.order_mut(order_id) {
        o.forced = true;
        o.assign_mode = Some(mode);
    }
    // 记下「还没被接受」。骑手点接受走 `accept_assign`，点拒绝走
    // `reject_order`——后者靠这个标记才知道该吃拒单额度而不是扣 5 元罚款。
    if let Some(r) = world.rider_mut(rider_id) {
        r.assign_pending = Some(order_id);
        // 只有**真强制**才记经历。这个函数同时也承担普通派单（`mode = Offer`，
        // 来自 LLM / 本地算法 / 控制端「指派单」），那种单骑手还能拒，标成
        // `Forced` 就是撒谎。判的是上面被 `forced_offline` 纠正过的**生效值**：
        // 拒单额度用完被迫下线的人，收到的一切派单都是强制的。
        if mode == AssignMode::Forced {
            r.push_episode(RiderEpisode::new(
                now,
                EpisodeKind::Forced,
                Some(order_id),
                0,
                "被强制派单",
            ));
        }
    }
    Ok(assignment)
}

/// 改派的回执。
///
/// 为什么要带「上一手是谁」：改派之后世界已经查不到这段关系了（单已经写在新骑手名下），
/// 而事件要写原骑手的名字。让 `reassign` 把这段关系交出来，比让每个调用方在动手前
/// 自己偷看一眼世界要稳——后者总有忘的那天（忘了就变成一条没有「从谁手上」的改派日志）。
#[derive(Debug)]
pub struct ReassignOutcome {
    pub assignment: Assignment,
    /// 原骑手。
    pub from_rider: RiderId,
    pub from_rider_name: String,
    /// 改派那一刻原骑手卡在哪一段（`to_shop` / `waiting_food`）。
    pub phase: Phase,
}

/// 改派（控制端动作）：把**还没取到餐**的单从原骑手手上转给另一个骑手。
///
/// # 为什么只允许「取餐中」
///
/// 判定落在骑手身上的那段腿（[`Phase::ToShop`] / [`Phase::WaitingFood`]），
/// 与 `OrderStatus::Assigned` 等价：餐还在商家手里，站长才有得调。
/// 一旦取到餐（`PickedUp`），保温、餐损、超时责任全在原骑手车上，
/// 现实里没有人会把这袋饭从别人箱子里拎出来交给第三个人——所以这里直接拒掉。
///
/// # 与「重投回大厅」的区别
///
/// 重投是**原骑手不要了**（拒单 / 取消）：单带着加价回大厅重新广播，谁都能抢。
/// 改派是**平台指定给谁**：不经过大厅、不看新骑手的接单意愿，但新骑手端照样弹确认
/// （`assign_pending`），他拒了才吃拒单额度——和强制指派同一套规矩。
///
/// # 账怎么算
///
/// 不重掷出餐时长、不做大厅空转补偿、不加价：
/// 出餐时长是商家的（原骑手等在店门口那几分钟不能白等），空转补偿是「平台让单干等」
/// 的账，而这段路是原骑手跑掉的——补给新骑手等于把别人的延误变成他的外快，
/// 还会让改派单永远判不了超时。
pub fn reassign(
    world: &mut World,
    order_id: OrderId,
    to_rider: RiderId,
    mode: AssignMode,
) -> Result<ReassignOutcome, ClaimError> {
    let now = world.elapsed_min;

    let from_rider = {
        let order = world.order(order_id).ok_or(ClaimError::OrderNotFound)?;
        if order.status != OrderStatus::Assigned {
            // 已取货 / 已送达 / 还在大厅无主，都不是改派的场景。
            return Err(ClaimError::WrongPhase);
        }
        order.assigned_to.ok_or(ClaimError::WrongPhase)?
    };
    if from_rider == to_rider {
        return Err(ClaimError::SameRider);
    }

    // 阶段要问骑手身上的腿，不能只看订单状态：状态同为「已指派」，
    // 人可能在去店路上，也可能已经在店里等餐，两者都在允许范围内——
    // 但**已经取到餐**（ToCustomer / ArrivedCustomer）时状态会变成 PickedUp，
    // 这里再兜一道，防止状态被谁写串了却放过去。
    let from_phase = world
        .rider(from_rider)
        .and_then(|r| r.held_phase(order_id))
        .ok_or(ClaimError::WrongPhase)?;
    if !matches!(from_phase, Phase::ToShop | Phase::WaitingFood) {
        return Err(ClaimError::WrongPhase);
    }

    let mode = {
        let rider = world.rider(to_rider).ok_or(ClaimError::RiderNotFound)?;
        // 与 `assign_forced` 同一套口径：被强制下线的人只能收强制单。
        let mode = if rider.forced_offline {
            AssignMode::Forced
        } else {
            mode
        };
        if !rider.online && !(rider.forced_offline && mode == AssignMode::Forced) {
            return Err(ClaimError::RiderOffline);
        }
        if rider.is_injured(now) {
            return Err(ClaimError::RiderInjured);
        }
        if rider.is_frozen(now) {
            return Err(ClaimError::RiderFrozen);
        }
        if rider.is_holding(order_id) {
            return Err(ClaimError::AlreadyClaimed);
        }
        if rider.held.len() as u32 >= rider.effective_max_held(&world.cfg) {
            return Err(ClaimError::HeldLimitReached);
        }
        mode
    };

    let from_name = world
        .rider(from_rider)
        .map(|r| r.name.clone())
        .unwrap_or_default();
    let to_name = world
        .rider(to_rider)
        .map(|r| r.name.clone())
        .unwrap_or_default();

    // 出餐钟跟着**商家**走，不跟着骑手走：原骑手已经在店门口等了一会儿、还剩 3 分钟出餐，
    // 那新骑手到店时就只该再等 3 分钟，而不是从头再等一炉（等于商家白做一锅）。
    // `prep_minutes` 正是「进等餐时倒计时多少分钟」（见 `tick::enter_waiting_food` 读它），
    // 所以改写它就是改写这单的出餐进度。还在去店路上（ToShop）时商家还没开火，不用动。
    if from_phase == Phase::WaitingFood {
        let left = world
            .rider(from_rider)
            .and_then(|r| r.held.iter().find(|h| h.order_id == order_id))
            .map(|h| h.remaining_min)
            .unwrap_or(0);
        if let Some(order) = world.order_mut(order_id) {
            order.prep_minutes = Some(left.max(1));
        }
    }

    // 摘单：`held` 与路线一起摘（`drop_order` 顺手 prune 空壳路线）。
    // 同时取消「还没确认」的指派窗口——单已经不在他手上了，那个确认弹窗必须跟着消失，
    // 否则他点「接受」会接受一张不属于他的单，点「拒绝」白白吃掉一次拒单额度。
    if let Some(rider) = world.rider_mut(from_rider) {
        rider.drop_order(order_id);
        if rider.assign_pending == Some(order_id) {
            rider.assign_pending = None;
        }
    }

    let mut assignment =
        ai::evaluate(world, to_rider, order_id).ok_or(ClaimError::OrderNotFound)?;
    assignment.source = DecisionSource::Manual;
    assignment.reason = format!(
        "控制端改派（{}）：{from_name}还没取到餐（{}），转给{to_name}",
        match mode {
            AssignMode::Offer => "指派单",
            AssignMode::Forced => "强制派单",
        },
        from_phase.label()
    );

    // 新骑手身上若还挂着上一张待确认的单，同样按「默认接下」收干净。
    let stale = world
        .rider(to_rider)
        .and_then(|r| r.assign_pending)
        .filter(|&p| p != order_id);
    if let Some(o) = stale.and_then(|prev| world.order_mut(prev)) {
        o.assign_mode = None;
    }

    if let Some(order) = world.order_mut(order_id) {
        order.assigned_to = Some(to_rider);
        // 和指派同理：新骑手端要弹确认，而不是「白捡一单」直接挂上。
        order.forced = true;
        order.assign_mode = Some(mode);
    }
    mount_on_rider(world, &assignment);
    if let Some(rider) = world.rider_mut(to_rider) {
        rider.assign_pending = Some(order_id);
    }
    world.stats.reassigns += 1;
    Ok(ReassignOutcome {
        assignment,
        from_rider,
        from_rider_name: from_name,
        phase: from_phase,
    })
}

/// 骑手确认接受一张强制指派单。
///
/// 订单在 `assign_forced` 时就已经挂到骑手身上了（世界状态必须立刻自洽，
/// 否则这单在别的端看起来还是无主的）。所以这里**不改任何调度状态**，
/// 只把 `assign_pending` 摘掉——从此这单就是骑手自己接的了，
/// 后面再取消就要按「主动取消」罚钱。
pub fn accept_assign(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<(), ClaimError> {
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    if rider.assign_pending != Some(order_id) {
        // 不是待确认的指派单：可能已经接受过，或者已经拒绝了。
        // 不报错——客户端的「接受」是幂等的，重发不该弹错。
        return Ok(());
    }
    rider.assign_pending = None;
    // 确认之后就不是「待选择的平台单」了：再取消要按主动取消罚钱，
    // 订单上也不该继续挂着派单方式。
    if let Some(o) = world.order_mut(order_id) {
        o.assign_mode = None;
    }
    Ok(())
}

/// 背单：绕路不超阈值就允许叠一单。
pub fn claim_extra(
    world: &mut World,
    order_id: OrderId,
    rider_id: RiderId,
) -> Result<(Assignment, i64), ClaimError> {
    if !world.cfg.backorder_enabled {
        return Err(ClaimError::BackOrderDisabled);
    }
    let rider = world.rider(rider_id).ok_or(ClaimError::RiderNotFound)?;
    if rider.held.is_empty() {
        // 手上没单，走普通抢单
        let a = try_claim(world, order_id, rider_id)?;
        return Ok((a, 0));
    }
    if rider.held.len() as u32 >= rider.effective_max_held(&world.cfg) {
        return Err(ClaimError::HeldLimitReached);
    }
    check_claimable(world, order_id, rider_id)?;

    // 绕路距离 = (骑手→新商家 + 新商家→新顾客) 减去 当前路线长度
    let cfg_backorder = world.cfg.backorder.clone();
    let assignment = ai::evaluate(world, rider_id, order_id).ok_or(ClaimError::OrderNotFound)?;
    let detour_m = {
        let r = world.rider(rider_id).unwrap();
        let o = world.order(order_id).unwrap();
        let extra = super::geo::haversine_m(r.pos(), o.merchant_pos()) as u32 + o.distance_m;
        extra.saturating_sub(rider_current_leg(world, rider_id))
    };
    if detour_m > cfg_backorder.detour_threshold_m * 3 {
        return Err(ClaimError::BackOrderDetourTooLong);
    }

    // 背单补偿 0.50 ~ 1.20 元，绕路越多补越多
    let ratio = (detour_m as f32 / (cfg_backorder.detour_threshold_m * 3) as f32).clamp(0.0, 1.0);
    let bonus = cfg_backorder.bonus_min_cents
        + ((cfg_backorder.bonus_max_cents - cfg_backorder.bonus_min_cents) as f32 * ratio).round()
            as i64;
    if let Some(o) = world.order_mut(order_id) {
        o.back_order = true;
        o.back_order_bonus_cents = bonus;
    }

    let mut assignment = assignment;
    assignment.reason = format!("背单 绕路 {detour_m}m 补 {}分", bonus);
    attach(world, &assignment);
    if let Some(o) = world.order_mut(order_id) {
        o.back_order = true;
        o.back_order_bonus_cents = bonus;
    }
    Ok((assignment, bonus))
}

/// 当前手持单的剩余行程长度（粗算，用于背单绕路判定）。
fn rider_current_leg(world: &World, rider_id: RiderId) -> u32 {
    let Some(rider) = world.rider(rider_id) else {
        return 0;
    };
    let Some(first) = rider.held.first() else {
        return 0;
    };
    let Some(order) = world.order(first.order_id) else {
        return 0;
    };
    match first.phase {
        Phase::ToShop => super::geo::haversine_m(rider.pos(), order.merchant_pos()) as u32,
        _ => order.distance_m,
    }
}

/// 把 AI / LLM（已校验）的分配落到世界上。
///
/// 与 `try_claim` 共用同一个 `attach`，因此「抢单改状态」永远只有一处，
/// 不可能出现客户端抢单和 AI 派单走上两条不同代码路径的情况。
pub fn apply_assignment(world: &mut World, assignment: &Assignment) {
    attach(world, assignment);
}

/// 超时 / 被取消的单的最后一手：**不允许流单**，强制指派给最近的骑手。
///
/// 与 [`try_claim`] 的区别：绕开抢单窗口、评分门槛和接单意愿评估，只看
/// 「谁离商家最近、还背得下」。真实平台在单快黄了的时候也是这么兜的
/// （扩大派单范围、直接塞单），所以这是**算法**决策，跟 LLM 无关——
/// 上报时来源是 [`DecisionSource::AlgorithmRescue`]。
///
/// 只派给**模拟骑手**：真人玩家在线时手里的单是他在玩的，AI 不抢。
///
/// 返回 `None` 表示一个骑手都派不出去（全离线 / 全受伤 / 都背满了），
/// 此时订单**继续留在大厅**（已经加价、窗口已重置），等下一轮再救。
/// 无论哪条路，订单都不会被判流单。
pub fn rescue_nearest(world: &mut World, order_id: OrderId) -> Option<Assignment> {
    let now = world.elapsed_min;
    let cfg = world.cfg.clone();
    let order = world.order(order_id)?;
    if order.status != OrderStatus::Pending {
        return None;
    }
    let merchant_pos = order.merchant_pos();

    // 最近的优先；距离一样就挑背单少的（更可能真跑得动）。
    let mut best: Option<(f64, usize, RiderId)> = None;
    for r in &world.riders {
        if r.kind != RiderKind::Simulated || !r.online {
            continue;
        }
        if r.is_frozen(now) || r.is_injured(now) {
            continue;
        }
        if r.held.len() as u32 >= r.effective_max_held(&cfg) {
            continue;
        }
        let d = super::geo::haversine_m(r.pos(), merchant_pos);
        let better = match best {
            None => true,
            Some((best_d, best_held, _)) => d < best_d || (d == best_d && r.held.len() < best_held),
        };
        if better {
            best = Some((d, r.held.len(), r.id));
        }
    }

    let (dist_m, _, rider_id) = best?;
    let mut assignment = ai::evaluate(world, rider_id, order_id)?;
    assignment.source = DecisionSource::AlgorithmRescue;
    assignment.reason = format!(
        "超时救单：重投已用尽，强制塞给最近的骑手（距商家约 {:.0}m）",
        dist_m
    );
    // 兜底也不能悄悄推翻角色表态：如果这单正是他刚拒/观望过的，
    // 必须在事件里写明「强制兜底」，不能伪装成普通派单。
    if let Some(kind) = world.was_refused(rider_id, order_id) {
        assignment.reason.push_str(&format!(
            "；该骑手此前{}过此单，记作强制兜底",
            match kind {
                crate::sim::world::RefusalKind::Reject => "拒绝",
                crate::sim::world::RefusalKind::Pass => "观望",
            }
        ));
    }
    attach(world, &assignment);
    world.stats.orders_rescued += 1;
    Some(assignment)
}

/// 把一笔强制指派包成推给控制台的事件（与 AI 派单共用 `order_claimed`）。
///
/// `forced` 置位是为了让人一眼看出「这单不是谁抢的，是系统塞的」。
pub fn claimed_event(world: &World, a: &Assignment) -> SimEvent {
    SimEvent::OrderClaimed {
        order_id: a.order,
        rider_id: a.rider,
        rider_name: world
            .rider(a.rider)
            .map(|r| r.name.clone())
            .unwrap_or_default(),
        quoted_fee_cents: world
            .order(a.order)
            .map(|o| o.quoted_fee_cents())
            .unwrap_or(0),
        forced: true,
        assign_mode: None,
    }
}

/// 真正把订单挂到骑手身上。这是「抢单」唯一改状态的地方。
fn attach(world: &mut World, assignment: &Assignment) {
    let now = world.elapsed_min;

    // 出餐耗时：商家均值 × 高峰系数 × 抖动 ±20%
    let prep = {
        let merchant_avg = world.avg_prep_minutes(
            world
                .order(assignment.order)
                .map(|o| o.merchant_id)
                .unwrap_or(0),
        );
        let peak = if world.cfg.is_peak(world.sim_minute) {
            PEAK_PREP_FACTOR
        } else {
            1.0
        };
        let extreme = if world.weather.is_storm() && world.cfg.is_peak(world.sim_minute) {
            STORM_PREP_FACTOR
        } else {
            1.0
        };
        let jitter: f32 = world.rng.random_range(0.8..1.2);
        ((merchant_avg as f32 * peak * extreme * jitter).round() as u32).max(1)
    };

    if let Some(order) = world.order_mut(assignment.order) {
        order.status = OrderStatus::Assigned;
        order.assigned_to = Some(assignment.rider);
        order.prep_minutes = Some(prep);
        // 订单在大厅里空转的那段时间不是接单骑手的账。
        // 骑手刚接单就出发，却要替平台在大厅里待的那十几分钟买单，
        // 等于「接单即超时」。重投退回时已有 `renew_promise` 兜底，
        // 但**首次**派出去之前的空转没人管——这里补上（见 `Order::credit_hall_idle`）。
        order.credit_hall_idle(now);
    }

    mount_on_rider(world, assignment);
    world.stats.claims += 1;
}

/// 把单装配到骑手身上：`held` 记「手上有哪些单」，路线记「脚步往哪迈」。
///
/// **只动骑手，不动订单**——订单状态与出餐时长是 [`attach`]（从大厅首派）的事。
/// 抽出来是因为改派（[`reassign`]）要同一段装配：单已经挂在某人身上，只是换个人驮。
/// 两边各写一遍，迟早长歪（比如忘了给路线插腿，接手的人就会一直站在原地看着单不动）。
fn mount_on_rider(world: &mut World, assignment: &Assignment) {
    let now = world.elapsed_min;
    let back_order = world
        .order(assignment.order)
        .map(|o| o.back_order)
        .unwrap_or(false);
    let shop = world.order(assignment.order).map(|o| o.merchant_pos());

    if let Some(rider) = world.rider_mut(assignment.rider) {
        let to_shop = assignment.plan.to_shop_min.max(1);
        rider.held.push(HeldOrder::new(
            assignment.order,
            Phase::ToShop,
            to_shop,
            back_order,
            now,
        ));
        // 路线：已有路线就把取餐腿插进去（自动排到第一个送达腿之前，
        // 保证餐先取齐），没有就起一条。
        //
        // 合并单就是在这里发生的：第二单不再自己找路，而是并入同一串腿。
        if let Some(shop) = shop {
            let leg = RouteLeg::new(assignment.order, LegKind::Pickup, shop, to_shop);
            match rider.route.as_mut() {
                Some(route) => route.push_leg(leg),
                None => rider.route = Some(RouteTask::from_pickup(assignment.order, shop, to_shop)),
            }
        }
    }
}

/// 骑手动作产生的副作用事件。
pub fn state_event(world: &World, rider_id: RiderId) -> Option<SimEvent> {
    let rider = world.rider(rider_id)?;
    Some(SimEvent::RiderStateChanged {
        rider_id,
        rider: Box::new(super::event::RiderBrief::public(
            rider,
            &world.cfg,
            world.elapsed_min,
        )),
    })
}

/// 上下线。
pub fn set_online(
    world: &mut World,
    rider_id: RiderId,
    online: bool,
) -> Result<Vec<SimEvent>, ClaimError> {
    let cfg = world.cfg.clone();
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    // 拒单额度用尽被踢下线的人，今天就是不能再上——这是惩罚本身，
    // 不是「手滑点了上线」的提示。次日日结才清 `forced_offline`。
    if online && rider.forced_offline {
        return Err(ClaimError::ForcedOffline);
    }
    // 真人只在实时档跑：模拟档的世界被倍速了，秒级出餐与真实距离都失真，
    // 让真人接进来会得到一套「明明 30 米却说没到」的怪异体验。
    if online && rider.kind == RiderKind::Human && !cfg.realtime {
        return Err(ClaimError::RealtimeOnly);
    }
    if !online && !rider.held.is_empty() {
        // 手上还有单不能下线
        return Err(ClaimError::WrongPhase);
    }
    rider.online = online;
    if !online {
        rider.fatigue = (rider.fatigue - cfg.fatigue.per_rest_10min).max(0.0);
        // 收工是唯一「主动回情绪」的手段：下线喘口气，心情回来一点。
        rider.shift_mood(cfg.mood.per_rest, &cfg);
    }
    Ok(state_event(world, rider_id).into_iter().collect())
}

/// 切速度档位。
pub fn set_speed_mode(
    world: &mut World,
    rider_id: RiderId,
    mode: SpeedMode,
) -> Result<Vec<SimEvent>, ClaimError> {
    let cfg = world.cfg.clone();
    if mode == SpeedMode::Tolerant && !cfg.allow_speeding {
        return Err(ClaimError::FeatureDisabled);
    }
    if mode == SpeedMode::Unrestricted && !cfg.allow_unrestricted {
        return Err(ClaimError::FeatureDisabled);
    }
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    rider.speed_mode = mode;
    Ok(state_event(world, rider_id).into_iter().collect())
}

/// 真人「人没到、手先到」的容忍线：这一段路走了 85% 以上就算到了。
///
/// 留 15% 的余量是因为倒计时取整——站在店门口时腿上可能还剩 1 分钟，
/// 卡死在 100% 会让人觉得「明明到了却点不了」。AI 不走这条闸门。
const OFFSITE_TOLERANCE: f32 = 0.85;

/// 人是不是已经站在目的地的圈里。`radius_m == 0` 表示这条放行理由关闭。
///
/// 这是**独立的第三条放行理由**：违规开关（人没到也能点）、时间进度走满、
/// 真实坐标进圈。三者任一成立就放行，互不影响。
fn in_arrive_radius(radius_m: u32, from: LatLng, to: LatLng) -> bool {
    radius_m > 0 && haversine_m(from, to) <= radius_m as f64
}

/// 到达商家（确认）。真人骑手必须点，倒计时归零后由 sim 兜底推进。
///
/// 控制端没开「允许真人违规操作」时，路没走完就点这里会被拒（`OFFSITE_OP`）。
pub fn arrive_shop(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<Vec<SimEvent>, ClaimError> {
    let now = world.elapsed_min;
    let allow_violation = world.cfg.allow_rider_violation;
    let radius_m = world.cfg.arrive_radius_m;
    let human = world
        .rider(rider_id)
        .is_some_and(|r| r.kind == RiderKind::Human);
    // 借 `rider_mut` 之前先把「人在哪、店在哪」抄出来——同一条 world 上不能再借。
    let rider_pos = world.rider(rider_id).map(|r| r.pos());
    let shop_pos = world.order(order_id).map(|o| o.merchant_pos());
    // 等餐的秒级起点必须记真实墙钟，否则 `pump_waiting` 不知道从什么时候算。
    let wall = world.wall_ms;
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    let held = rider
        .held_mut(order_id)
        .ok_or(ClaimError::NotAssignedToYou)?;
    if held.phase != Phase::ToShop {
        return Err(ClaimError::WrongPhase);
    }
    if human && !allow_violation && held.leg_progress() < OFFSITE_TOLERANCE {
        // 「进度没走满」不等于「人没到」：GPS 已经在 100 米内就认。
        let arrived = rider_pos
            .zip(shop_pos)
            .is_some_and(|(p, t)| in_arrive_radius(radius_m, p, t));
        if !arrived {
            return Err(ClaimError::OffsiteOp);
        }
    }
    held.set_leg(Phase::WaitingFood, 1);
    held.awaiting_ack = false;
    held.remaining_min = 0;
    held.wait_started_min = now;
    held.wait_started_wall_ms = wall;
    held.wait_fined = false;
    // 到店 = 取餐腿跑完。同店多单一起出队，别让第二单再排一次到店。
    rider.complete_pickup_legs_at_current();
    Ok(state_event(world, rider_id).into_iter().collect())
}

/// 到达顾客。同 [`arrive_shop`]，路没走完就点会被拒（除非控制端放行）。
pub fn arrive_customer(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<Vec<SimEvent>, ClaimError> {
    let allow_violation = world.cfg.allow_rider_violation;
    let radius_m = world.cfg.arrive_radius_m;
    let human = world
        .rider(rider_id)
        .is_some_and(|r| r.kind == RiderKind::Human);
    let rider_pos = world.rider(rider_id).map(|r| r.pos());
    let target = world.order(order_id).map(|o| o.customer_pos());
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    let held = rider
        .held_mut(order_id)
        .ok_or(ClaimError::NotAssignedToYou)?;
    if held.phase != Phase::ToCustomer {
        return Err(ClaimError::WrongPhase);
    }
    if human && !allow_violation && held.leg_progress() < OFFSITE_TOLERANCE {
        let arrived = rider_pos
            .zip(target)
            .is_some_and(|(p, t)| in_arrive_radius(radius_m, p, t));
        if !arrived {
            return Err(ClaimError::OffsiteOp);
        }
    }
    held.set_leg(Phase::ArrivedCustomer, 1);
    held.awaiting_ack = false;
    held.remaining_min = 0;
    Ok(state_event(world, rider_id).into_iter().collect())
}

/// 完成交付：结算 + 从手持单里移除。
pub fn deliver(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<Vec<SimEvent>, ClaimError> {
    let allow_violation = world.cfg.allow_rider_violation;
    let radius_m = world.cfg.arrive_radius_m;
    let customer_pos = world.order(order_id).map(|o| o.customer_pos());
    let (phase, human, progress, rider_pos) = {
        let rider = world.rider(rider_id).ok_or(ClaimError::RiderNotFound)?;
        let held = rider
            .held
            .iter()
            .find(|h| h.order_id == order_id)
            .ok_or(ClaimError::NotAssignedToYou)?;
        (
            held.phase,
            rider.kind == RiderKind::Human,
            held.leg_progress(),
            rider.pos(),
        )
    };
    if phase != Phase::ArrivedCustomer {
        // 真人还在路上就点「送达」——这正是最典型的那种违规操作。
        // 「快到了」按到达算；差得远时不放行就拒，放行就一步送到
        // （不要求先点「到顾客」）。
        if phase != Phase::ToCustomer || !human {
            return Err(ClaimError::WrongPhase);
        }
        if progress < OFFSITE_TOLERANCE && !allow_violation {
            let arrived = customer_pos.is_some_and(|t| in_arrive_radius(radius_m, rider_pos, t));
            if !arrived {
                return Err(ClaimError::OffsiteOp);
            }
        }
    }
    let now = world.elapsed_min;
    let cfg = world.cfg.clone();

    let mut events = Vec::new();
    let mut order = world
        .order_mut(order_id)
        .ok_or(ClaimError::OrderNotFound)?
        .clone();
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;

    let (entry, late) = economy::settle_delivery(&cfg, rider, &mut order, now);
    let takehome = rider.takehome_cents();
    let hourly = rider.hourly_wage_cents();
    rider.drop_order(order_id);
    let rider_name = rider.name.clone();
    world.stats.orders_delivered += 1;
    if late {
        world.stats.orders_late += 1;
    }

    // 落库：把结算后的订单写回
    if let Some(slot) = world.order_mut(order_id) {
        slot.status = order.status;
        slot.delivered_at_min = order.delivered_at_min;
    }
    // 位置挪到顾客处
    let dest = order.customer_pos();
    if let Some(r) = world.rider_mut(rider_id) {
        r.set_pos(dest);
    }

    events.push(SimEvent::OrderDelivered {
        order_id,
        rider_id,
        rider_name,
        late,
        takehome_cents: takehome,
        hourly_wage_cents: hourly,
    });
    events.push(SimEvent::RiderFinance {
        rider_id,
        delta_cents: entry.amount_cents,
        kind: entry.kind.clone(),
        reason: entry.reason.clone(),
        takehome_cents: takehome,
        hourly_wage_cents: hourly,
    });
    // 活动奖金是**额外一笔**：不参与本单的抽水 / 超时罚款计算，达标的当场入账。
    // 放在这里而不是 `economy` 里面，是因为它跟这一单的钱怎么算完全无关。
    events.extend(super::activity::credit(world, rider_id));
    if late {
        events.push(SimEvent::FineIssued {
            rider_id,
            kind: "deliver_timeout".into(),
            amount_cents: cfg.fine.deliver_timeout_cents,
            reason: "送达超时".into(),
        });
    }
    // 背单全崩：任一单超时，全部手持单都罚
    if late {
        let held_ids = world
            .rider(rider_id)
            .map(|r| r.held_ids())
            .unwrap_or_default();
        for other in held_ids {
            if let Some(r) = world.rider_mut(rider_id) {
                economy::issue_fine(
                    r,
                    &cfg,
                    cfg.fine.backorder_collapse_cents,
                    "backorder_collapse",
                    format!("背单全崩：订单 #{order_id} 超时，手持单 #{other} 连坐"),
                    Some(other),
                    now,
                );
            }
            events.push(SimEvent::FineIssued {
                rider_id,
                kind: "backorder_collapse".into(),
                amount_cents: cfg.fine.backorder_collapse_cents,
                reason: format!("背单全崩，手持单 #{other} 连坐"),
            });
        }
    }
    if let Some(ev) = state_event(world, rider_id) {
        events.push(ev);
    }
    Ok(events)
}

/// 拒绝订单。
///
/// 分两种情况，代价**完全不同**：
///
/// 1. **拒绝系统指派单**（`rider.assign_pending` 正指向它）——骑手还没点接受，
///    这单是平台硬塞过来的。代价是吃掉一次**每日拒单额度**（`max_rejects_per_day`），
///    **不罚款**；额度用完就直接拒不掉（[`ClaimError::RejectLimitReached`]），
///    指派什么就得送什么，并且**当场强制下线**（当天不能再自己上线）。
///    强制派单（[`AssignMode::Forced`]）连这一步都没有，直接
///    [`ClaimError::AssignForced`] 挡回去。
/// 2. **取消已经接下的单**——骑手自己反悔，罚 `fine.cancel_cents`（5 元），
///    重投次数照算。
///
/// 两种情况订单都**退回大厅加价重投**，绝不流单——真实场景里骑手不要这单，
/// 平台会把单转给下一个骑手，不能让顾客的饭凭空消失。
/// 拒单额度用尽：当场下线，今天不许自己再上。
///
/// **手上的单不释放**：`tick::advance_riders` 不看 `online`，人照样把餐送完。
/// 他失去的只是「挑单」的权利——不能抢大厅，之后平台要派只能按强制派单塞。
fn force_offline(rider: &mut Rider) {
    rider.online = false;
    rider.forced_offline = true;
}

pub fn reject_order(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<Vec<SimEvent>, ClaimError> {
    let now = world.elapsed_min;
    let cfg = world.cfg.clone();

    // ---- 情况 1：拒绝一张还没接受的指派单 ----
    let pending = world
        .rider(rider_id)
        .is_some_and(|r| r.assign_pending == Some(order_id));
    if pending {
        // 强制派单没有「拒绝」这个动作。客户端的按钮已经藏了，这里再兜一道：
        // 旧客户端 / 手搓请求不能把它当成指派单拒掉。
        if world.order(order_id).and_then(|o| o.assign_mode) == Some(AssignMode::Forced) {
            return Err(ClaimError::AssignForced);
        }

        let limit = cfg.max_rejects_per_day;
        let (quota_full, exhausted) = {
            let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
            if limit > 0 && rider.rejected >= limit {
                // 额度已满。这一单**拒不掉**——它就是你的了，所以顺手摘掉
                // 「待确认」标记：否则骑手会卡在一个既拒不掉、又退不掉的单上
                // （拒绝被额度挡住，退回又要先过同一个判断）。
                //
                // 命令仍然算失败，客户端据此弹「你今天拒绝已超出上限」——
                // 这是唯一会让骑手看见「拒绝被拒」的路径。
                rider.assign_pending = None;
                force_offline(rider);
                (true, true)
            } else {
                rider.assign_pending = None;
                rider.rejected += 1;
                rider.drop_order(order_id);
                // 拒满额度的**当下**就下线，不等下一单：这是惩罚的落点。
                let exhausted = limit > 0 && rider.rejected >= limit;
                if exhausted {
                    force_offline(rider);
                }
                (false, exhausted)
            }
        };
        // 拒绝窗口到此为止。拒不掉的那张也一样：它已经归骑手了，
        // 不该再挂着「待选择」的派单方式。
        if let Some(o) = world.order_mut(order_id) {
            o.assign_mode = None;
        }
        if quota_full {
            return Err(ClaimError::RejectLimitReached);
        }
        let used = world.rider(rider_id).map(|r| r.rejected).unwrap_or(0);
        world.release_to_hall(order_id);
        // 走到这里才是「拒单生效」：额度用尽那条路在上面已经 `return Err`，
        // 强制派单更早就被 `AssignForced` 挡回去了，两者都不会留下经历。
        if let Some(rider) = world.rider_mut(rider_id) {
            rider.push_episode(RiderEpisode::new(
                now,
                EpisodeKind::Refused,
                Some(order_id),
                0,
                "拒绝指派单",
            ));
        }
        let mut events = vec![SimEvent::AssignRejected {
            rider_id,
            order_id,
            used,
            limit,
            forced_offline: exhausted,
        }];
        // 下线要让客户端 / 控制台看见，靠状态事件刷新。
        if exhausted {
            events.extend(state_event(world, rider_id));
        }
        return Ok(events);
    }

    // ---- 情况 2：取消一张已经接下的单 ----
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    if rider.is_holding(order_id) {
        economy::issue_fine(
            rider,
            &cfg,
            cfg.fine.cancel_cents,
            "cancel",
            format!("主动取消已接订单 #{order_id}"),
            Some(order_id),
            now,
        );
        rider.drop_order(order_id);

        // 回大厅重投，**绝不流单**：窗口内还能被人抢；
        // 窗口过了还没人接，由 tick 统一走强制指派（见 `tick` 第 4 步）。
        world.release_to_hall(order_id);
        return Ok(vec![SimEvent::FineIssued {
            rider_id,
            kind: "cancel".into(),
            amount_cents: cfg.fine.cancel_cents,
            reason: "取消已接订单".into(),
        }]);
    }
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    rider.rejected += 1;
    Ok(vec![])
}

/// 催单：有概率被拒，扣评分。
/// 报备「商家出餐慢」。
///
/// **只挂记，不加时。** 加时发生在出餐那一刻（见 `tick::finish_waiting`）：
/// 只有那时才知道到底等了多久；报备瞬间就加时，骑手会学会「到店先点一下」，
/// 等于白送时限。
///
/// 前置条件与催单一致：人必须已经在店里等餐（`Phase::WaitingFood`）。
/// 还在路上就报「出餐慢」，多半是自己没到，报了也不算数。
///
/// 重复报备是幂等的：保留第一次的时刻，不叠加。
pub fn report_slow(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<Vec<SimEvent>, ClaimError> {
    {
        let rider = world.rider(rider_id).ok_or(ClaimError::RiderNotFound)?;
        if rider.held_phase(order_id) != Some(Phase::WaitingFood) {
            return Err(ClaimError::WrongPhase);
        }
    }
    let now = world.elapsed_min;
    if let Some(order) = world.order_mut(order_id)
        && order.slow_reported_at_min.is_none()
    {
        order.slow_reported_at_min = Some(now);
    }
    // 报备本身不广播：它不改任何对外可见的状态，加时那刻才发 `OrderExtended`。
    Ok(Vec::new())
}

pub fn urge_order(
    world: &mut World,
    rider_id: RiderId,
    order_id: OrderId,
) -> Result<(bool, Vec<SimEvent>), ClaimError> {
    let cfg = world.cfg.clone();
    // 先掷骰子再借用骑手，避免同时可变借用 world.rng 和 world.riders。
    let success = world.rng.random_bool(0.5);
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    if rider.held_phase(order_id) != Some(Phase::WaitingFood) {
        return Err(ClaimError::WrongPhase);
    }
    let mut events = Vec::new();
    if !success {
        economy::adjust_rating(&cfg, rider, -0.01);
        events.push(SimEvent::FineIssued {
            rider_id,
            kind: "urge_rejected".into(),
            amount_cents: 0,
            reason: "催单被商家拒绝".into(),
        });
    }
    let rider = world.rider_mut(rider_id).ok_or(ClaimError::RiderNotFound)?;
    if let Some(h) = rider.held_mut(order_id) {
        h.remaining_min = h.remaining_min.saturating_sub(if success { 2 } else { 0 });
    }
    if let Some(ev) = state_event(world, rider_id) {
        events.push(ev);
    }
    Ok((success, events))
}

/// 评分分档（给 UI 显示可抢范围）。
pub fn tier_available(cfg: &SimConfig, rating: f32) -> Vec<OrderTier> {
    [OrderTier::Normal, OrderTier::Premium, OrderTier::Express]
        .into_iter()
        .filter(|t| economy::can_claim_tier(cfg, rating, *t))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{config::SimConfig, world::World};

    /// 造一个「骑手手上有一张还没确认的指派单」的世界。
    fn world_with_pending_assign(limit: u32) -> (World, RiderId, OrderId) {
        let cfg = SimConfig {
            sim_rider_count: 1,
            max_rejects_per_day: limit,
            ..Default::default()
        };
        let mut w = World::new_for_test(cfg, 42);
        let rid = w.sim_rider_ids()[0];
        let oid = w.generate_order_batch(1)[0];
        assign_forced(&mut w, oid, rid, AssignMode::Offer).expect("能强制指派");
        (w, rid, oid)
    }

    /// 造一个只有一个模拟骑手、且他没背单的世界。
    fn one_rider(seed: u64) -> (World, RiderId) {
        let cfg = SimConfig {
            sim_rider_count: 1,
            ..Default::default()
        };
        let w = World::new_for_test(cfg, seed);
        let rid = w.sim_rider_ids()[0];
        (w, rid)
    }

    /// 让骑手先背上 `n` 单：走真实的强制指派入口（它自己也查容量，所以只能塞到上限内）。
    fn hold_orders(w: &mut World, rid: RiderId, n: usize) -> Vec<OrderId> {
        (0..n)
            .map(|_| {
                let oid = w.generate_order_batch(1)[0];
                assign_forced(w, oid, rid, AssignMode::Offer).expect("上限以内该塞得进");
                oid
            })
            .collect()
    }

    /// 按 `cap_rider` 的写法下一条背单上限：**必须同时盖时间戳**。
    /// 只写 `cap_override` 不给 `set_at_elapsed`，跑过一轮 tick 后会被
    /// `expire_policies` 当成「缺字段的老存档」清掉（`world.rs:710-716`）。
    fn set_cap(w: &mut World, rid: RiderId, cap: u32) {
        let set_at_min = w.sim_minute as u64;
        let set_at_elapsed = w.elapsed_min;
        let r = w.rider_mut(rid).expect("骑手在");
        r.policy_override.cap_override = Some(cap);
        r.policy_override.set_at_min = set_at_min;
        r.policy_override.set_at_elapsed = Some(set_at_elapsed);
    }

    /// 大厅抢单：还有位置就该成功。
    ///
    /// 这条是护栏——容量判定不能把正常抢单一起挡掉。
    #[test]
    fn a_hall_claim_goes_through_while_there_is_room() {
        let (mut w, rid) = one_rider(7);
        hold_orders(&mut w, rid, 2);
        let oid = w.generate_order_batch(1)[0];
        assert_eq!(
            w.rider(rid).expect("骑手在").effective_max_held(&w.cfg),
            3,
            "前提：默认上限 3"
        );

        try_claim(&mut w, oid, rid).expect("第 3 单在容量之内");

        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.held.len(), 3);
        assert!(r.is_holding(oid), "新单要真的挂上去");
        assert_eq!(
            w.order(oid).expect("订单在").assigned_to,
            Some(rid),
            "订单也要指向这个骑手"
        );
    }

    /// 满载：手上已有 `effective_max_held` 单，不能再从大厅抢。
    ///
    /// 修复前这条会成功（`check_claimable` 只查日单量），持单数变成 4。
    /// 这里一并验证「被拒之后世界没有被改了一半」。
    #[test]
    fn a_hall_claim_is_refused_when_the_rider_is_full() {
        let (mut w, rid) = one_rider(11);
        hold_orders(&mut w, rid, 3);
        let oid = w.generate_order_batch(1)[0];

        let (held_before, pending_before, claims_before) = {
            let r = w.rider(rid).expect("骑手在");
            assert_eq!(r.held.len(), 3, "前提：已背满");
            (r.held_ids(), r.assign_pending, w.stats.claims)
        };

        let err = try_claim(&mut w, oid, rid).expect_err("满员不该再抢到单");
        assert_eq!(err, ClaimError::HeldLimitReached, "要复用既有的容量错误");
        assert_eq!(err.code(), "HELD_LIMIT_REACHED");

        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.held_ids(), held_before, "持单数不能变");
        assert_eq!(r.assign_pending, pending_before, "不该多挂一个待确认");
        let o = w.order(oid).expect("订单在");
        assert_eq!(o.status, OrderStatus::Pending, "单还得留在大厅");
        assert_eq!(o.assigned_to, None, "不能留下半截归属");
        assert!(!o.forced, "抢单失败不该带强制标记");
        assert_eq!(w.stats.claims, claims_before, "统计也不该动");
    }

    /// 每日上限与手持容量是两个理由，必须给两个错误码。
    ///
    /// 共用 `HELD_LIMIT_REACHED` 时，客户端只能含糊地提示「手上的单太多了」，
    /// 而真实原因是「今天不能再接了」——这两种情况骑手的下一步动作不同。
    #[test]
    fn a_daily_cap_rider_gets_its_own_error_code() {
        let (mut w, rid) = one_rider(17);
        w.cfg.max_orders_per_day = 1;
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.completed = 1;
            assert!(r.held.is_empty(), "前提：不是容量不足");
        }
        let oid = w.generate_order_batch(1)[0];

        let err = try_claim(&mut w, oid, rid).expect_err("到日上限不能再接");
        assert_eq!(err, ClaimError::DailyLimitReached);
        assert_eq!(err.code(), "DAILY_LIMIT_REACHED");
        assert_eq!(w.order(oid).expect("订单在").assigned_to, None);
    }

    /// `cap = 0` = 只把手上的送完，不再接新单：手上空着也接不了。
    ///
    /// 修复前能抢到：`is_free` 为真（只看手上有没有单），日单量也管不着。
    /// 顺带覆盖共用这道闸门的顺路背单（`claim_extra` 空手分支会转调 `try_claim`）。
    #[test]
    fn a_zero_cap_rider_cannot_claim_even_with_empty_hands() {
        let (mut w, rid) = one_rider(13);
        set_cap(&mut w, rid, 0);
        let o1 = w.generate_order_batch(1)[0];
        let o2 = w.generate_order_batch(1)[0];

        {
            let r = w.rider(rid).expect("骑手在");
            assert!(r.held.is_empty(), "前提：手上是空的");
            assert!(
                r.is_free(w.elapsed_min, &w.cfg),
                "前提：`is_free` 为真，正是漏掉的那条判据"
            );
            assert_eq!(r.effective_max_held(&w.cfg), 0, "前提：有效容量 0");
        }

        assert_eq!(
            try_claim(&mut w, o1, rid).expect_err("零容量不该接新单"),
            ClaimError::HeldLimitReached
        );
        assert_eq!(
            claim_extra(&mut w, o2, rid).expect_err("顺路背单走同一道闸门"),
            ClaimError::HeldLimitReached
        );

        assert!(w.rider(rid).expect("骑手在").held.is_empty());
        assert_eq!(w.order(o1).expect("订单在").status, OrderStatus::Pending);
        assert_eq!(w.order(o2).expect("订单在").status, OrderStatus::Pending);
    }

    /// 覆盖值低于配置上限：以覆盖值为准（`max_held = 3`，背上 1 单就抢不动）。
    #[test]
    fn a_lower_override_is_the_binding_limit_for_hall_claims() {
        let (mut w, rid) = one_rider(17);
        set_cap(&mut w, rid, 1);
        hold_orders(&mut w, rid, 1);
        let oid = w.generate_order_batch(1)[0];
        assert_eq!(
            w.rider(rid).expect("骑手在").effective_max_held(&w.cfg),
            1,
            "前提：覆盖值压过了配置的 3"
        );

        assert_eq!(
            try_claim(&mut w, oid, rid).expect_err("1 单就顶到覆盖值了"),
            ClaimError::HeldLimitReached
        );
        assert_eq!(w.rider(rid).expect("骑手在").held.len(), 1);
    }

    /// 覆盖值高于配置上限：不得突破硬上限（写 9 也只有 3 个位置）。
    #[test]
    fn a_higher_override_cannot_break_the_hard_ceiling() {
        let (mut w, rid) = one_rider(19);
        w.cfg.backorder.max_held = 3;
        set_cap(&mut w, rid, 9);
        hold_orders(&mut w, rid, 3);
        let oid = w.generate_order_batch(1)[0];
        assert_eq!(
            w.rider(rid).expect("骑手在").effective_max_held(&w.cfg),
            3,
            "前提：覆盖不能突破配置上限"
        );

        assert_eq!(
            try_claim(&mut w, oid, rid).expect_err("覆盖 9 不等于有 9 个位置"),
            ClaimError::HeldLimitReached
        );
        assert_eq!(w.rider(rid).expect("骑手在").held.len(), 3);
    }

    /// 救单可以推翻角色的拒绝，但必须**写明是强制兜底**，不能伪装成普通派单。
    #[test]
    fn rescue_records_a_previous_refusal_as_a_forced_fallback() {
        let cfg = SimConfig {
            sim_rider_count: 1,
            ..Default::default()
        };
        let mut w = World::new_for_test(cfg, 42);
        let rid = w.sim_rider_ids()[0];
        let oid = w.generate_order_batch(1)[0];
        w.record_refusals(&[crate::sim::ai::LlmRefusal {
            rider: rid,
            order: oid,
            kind: crate::sim::world::RefusalKind::Reject,
            reason: "不想接".into(),
        }]);

        let a = rescue_nearest(&mut w, oid).expect("能救");
        assert_eq!(a.source, DecisionSource::AlgorithmRescue);
        // 控制台读的是事件里的逐条来源，落盘的那一份也得是救单来源。
        assert_eq!(a.to_event().source, DecisionSource::AlgorithmRescue);
        assert!(
            a.reason.contains("强制兜底"),
            "救单理由必须标明例外：{}",
            a.reason
        );
        assert!(!w.rider(rid).unwrap().held.is_empty(), "单最终还是要落地");
    }

    #[test]
    fn rejecting_a_forced_assign_eats_quota_and_returns_to_hall() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        let evs = reject_order(&mut w, rid, oid).expect("第一次拒单应成功");
        assert!(
            matches!(
                evs.as_slice(),
                [SimEvent::AssignRejected {
                    rider_id,
                    order_id,
                    used: 1,
                    limit: 6,
                    forced_offline: false,
                }] if *rider_id == rid && *order_id == oid
            ),
            "拒指派单要回一条 assign_rejected，带上已用/上限：{evs:?}"
        );

        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.rejected, 1);
        assert_eq!(r.assign_pending, None, "拒完就不该再挂着待确认");
        assert!(r.held.is_empty(), "单要从骑手手上摘掉");
        // 拒一张**没接受的指派单**只是把单还给平台，不罚钱——那是「取消已接单」的代价。
        assert_eq!(r.cash_cents, 0);
        assert_eq!(r.fines_cents, 0);
        assert_eq!(
            w.order(oid).expect("订单在").status,
            OrderStatus::Pending,
            "退回大厅继续等人接，绝不流单"
        );
    }

    /// 拒满额度 = 当场强制下线：当天不能再上线，之后平台只能派强制单。
    #[test]
    fn exhausting_the_quota_forces_the_rider_offline() {
        let (mut w, rid, oid) = world_with_pending_assign(1);
        let evs = reject_order(&mut w, rid, oid).expect("用掉唯一一次额度");
        assert!(
            matches!(
                evs.as_slice(),
                [
                    SimEvent::AssignRejected {
                        used: 1,
                        limit: 1,
                        forced_offline: true,
                        ..
                    },
                    SimEvent::RiderStateChanged { .. }
                ]
            ),
            "最后一拒要带上「已被强制下线」，并刷一条状态事件：{evs:?}"
        );

        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.rejected, 1);
        assert!(r.forced_offline, "拒满额度要被强制下线");
        assert!(!r.online, "强制下线就是下线");
        assert!(r.held.is_empty(), "被拒的那张已经回大厅");

        // 不能自己再上线：这是惩罚，不是「手滑点了上线」的提示。
        let err = set_online(&mut w, rid, true).expect_err("今天不许自己上线");
        assert_eq!(err, ClaimError::ForcedOffline);
        assert_eq!(err.code(), "FORCED_OFFLINE");
        assert_eq!(err.message(), "今天已被强制下线，明天再来");

        // 平台派的单只能以强制派单形式进来：即使控制端选的是「指派单」。
        let oid2 = w.generate_order_batch(1)[0];
        assign_forced(&mut w, oid2, rid, AssignMode::Offer).expect("离线也能被塞强制单");
        assert_eq!(
            w.order(oid2).expect("订单在").assign_mode,
            Some(AssignMode::Forced),
            "被强制下线的人没有挑单权，指派单要纠正成强制单"
        );
        let err = reject_order(&mut w, rid, oid2).expect_err("强制派单拒不掉");
        assert_eq!(err, ClaimError::AssignForced);
        assert_eq!(err.code(), "ASSIGN_FORCED");
        assert_eq!(
            w.order(oid2).expect("订单在").status,
            OrderStatus::Assigned,
            "拒不掉就等于接下了"
        );
    }

    /// 额度在运行期被调小（或存档跨天没清干净）时的兜底：拒不动，且补上下线。
    /// 正常玩不会走到这里——上一单拒满的那一刻人已经下线了。
    #[test]
    fn quota_guard_still_blocks_rejection_without_prior_offline() {
        let (mut w, rid, oid) = world_with_pending_assign(1);
        w.rider_mut(rid).expect("骑手在").rejected = 1;

        let err = reject_order(&mut w, rid, oid).expect_err("额度满就必须挡住");
        assert_eq!(err, ClaimError::RejectLimitReached);
        assert_eq!(err.code(), "REJECT_LIMIT_REACHED");
        assert_eq!(err.message(), "你今天拒绝已超出上限");

        let r = w.rider(rid).expect("骑手在");
        assert!(r.forced_offline, "兜底分支也要补上强制下线");
        assert_eq!(r.rejected, 1, "被挡下的拒绝不许把额度继续往上加");
        assert_eq!(r.held.len(), 1, "单还是骑手的，不许被摘走");
        assert_eq!(
            r.assign_pending, None,
            "拒不掉要顺手摘掉待确认标记，否则骑手会卡在拒不掉也退不掉的单上"
        );
    }

    /// 日结之后额度与「强制下线」一起解封。
    #[test]
    fn day_close_lifts_the_forced_offline() {
        let (mut w, rid, oid) = world_with_pending_assign(1);
        reject_order(&mut w, rid, oid).expect("用掉唯一一次额度");
        assert!(w.rider(rid).expect("骑手在").forced_offline);

        let cfg = w.cfg.clone();
        let rider = w.rider_mut(rid).expect("骑手在");
        economy::close_day(&cfg, rider);
        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.rejected, 0);
        assert!(!r.forced_offline, "新的一天要能重新上线");
        set_online(&mut w, rid, true).expect("日结后可以上线");
    }

    #[test]
    fn zero_limit_means_no_cap() {
        let (mut w, rid, oid) = world_with_pending_assign(0);
        let evs = reject_order(&mut w, rid, oid).expect("0 表示不限，第一次当然能拒");
        assert!(
            matches!(
                evs.as_slice(),
                [SimEvent::AssignRejected {
                    limit: 0,
                    used: 1,
                    ..
                }]
            ),
            "上限 0 要原样透传成「不限」：{evs:?}"
        );

        // 再拒几轮也不该被挡住。
        for _ in 0..3 {
            let id = w.generate_order_batch(1)[0];
            assign_forced(&mut w, id, rid, AssignMode::Offer).expect("能强制指派");
            reject_order(&mut w, rid, id).expect("0 = 不限，永远拒得掉");
        }
        assert_eq!(w.rider(rid).expect("骑手在").rejected, 4);
    }

    /// 接受之后再取消 = 主动取消，罚钱但**不吃拒单额度**。
    ///
    /// 这是 `assign_pending` 存在的全部理由：分不清这两种情况，就会把
    /// 「不要系统塞来的单」和「自己反悔不送了」按同一个代价处理。
    #[test]
    fn accepting_then_cancelling_costs_a_fine_not_quota() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        accept_assign(&mut w, rid, oid).expect("接受应成功");
        assert_eq!(w.rider(rid).expect("骑手在").assign_pending, None);
        // 幂等：重复接受不报错、不改状态（客户端重发不该弹错）。
        accept_assign(&mut w, rid, oid).expect("重复接受是幂等的");

        let cancel_cents = w.cfg.fine.cancel_cents;
        let evs = reject_order(&mut w, rid, oid).expect("取消已接单应成功");
        assert!(
            matches!(evs.as_slice(), [SimEvent::FineIssued { .. }]),
            "取消已接单要开罚单：{evs:?}"
        );
        let r = w.rider(rid).expect("骑手在");
        assert_eq!(r.rejected, 0, "取消已接单不该算作拒单");
        assert_eq!(
            r.cash_cents, -cancel_cents,
            "钱包允许为负：罚单直接扣成负数"
        );
        assert_eq!(r.fines_cents, cancel_cents);
    }

    /// 造一个「两个骑手，`from` 手上有一张已接、还没取餐的单」的世界。
    fn world_with_two_riders() -> (World, RiderId, RiderId, OrderId) {
        let cfg = SimConfig {
            sim_rider_count: 2,
            ..Default::default()
        };
        let mut w = World::new_for_test(cfg, 7);
        let ids = w.sim_rider_ids();
        let (from, to) = (ids[0], ids[1]);
        let oid = w.generate_order_batch(1)[0];
        assign_forced(&mut w, oid, from, AssignMode::Offer).expect("能强制指派");
        accept_assign(&mut w, from, oid).expect("能接单");
        (w, from, to, oid)
    }

    #[test]
    fn reassign_moves_an_unpicked_order_between_riders() {
        let (mut w, from, to, oid) = world_with_two_riders();
        let promise_before = w.order(oid).expect("订单在").promised_minutes;
        // 模拟「这单在大厅里空转了 20 分钟」：改派不该把这段时间补给新骑手。
        w.elapsed_min += 20;
        w.sim_minute += 20;

        let out = reassign(&mut w, oid, to, AssignMode::Offer).expect("还没取餐，应能改派");
        assert_eq!(out.from_rider, from);
        assert_eq!(out.phase, Phase::ToShop, "原骑手在去店路上");

        let f = w.rider(from).expect("原骑手在");
        assert!(f.held.is_empty(), "单要从原骑手手上摘掉");
        assert_eq!(f.assign_pending, None, "没确认的指派窗口必须一起取消");

        let t = w.rider(to).expect("新骑手在");
        assert_eq!(t.held.len(), 1);
        assert_eq!(t.held[0].order_id, oid);
        assert_eq!(t.held[0].phase, Phase::ToShop);
        assert_eq!(t.assign_pending, Some(oid), "新骑手端要弹确认");
        assert!(t.route.is_some(), "取餐腿得装进路线，否则他会站着不动");

        let o = w.order(oid).expect("订单在");
        assert_eq!(o.assigned_to, Some(to));
        assert_eq!(o.status, OrderStatus::Assigned);
        assert!(o.forced, "改派和强制指派同一套规矩：要确认，不是白捡");
        assert_eq!(
            o.promised_minutes, promise_before,
            "大厅空转是平台的账，不许补给新骑手（补了这单就永远判不了超时）"
        );
        assert_eq!(w.stats.reassigns, 1);
    }

    /// 餐一旦离手，责任随人走——**失败必须是干净的失败**（人没换、单没动）。
    #[test]
    fn reassign_refuses_orders_already_in_hand() {
        let (mut w, from, to, oid) = world_with_two_riders();
        w.rider_mut(from).expect("骑手在").held[0].set_leg(Phase::ToCustomer, 8);
        w.order_mut(oid).expect("订单在").status = OrderStatus::PickedUp;

        let err = reassign(&mut w, oid, to, AssignMode::Offer).expect_err("取到餐之后不许改派");
        assert_eq!(err, ClaimError::WrongPhase);
        assert_eq!(w.order(oid).expect("订单在").assigned_to, Some(from));
        assert_eq!(w.rider(to).expect("新骑手在").held.len(), 0);
        assert_eq!(
            w.rider(from).expect("原骑手在").held.len(),
            1,
            "原骑手不该丢单"
        );
        assert_eq!(w.stats.reassigns, 0);
    }

    #[test]
    fn reassign_checks_the_receiving_rider() {
        let (mut w, from, to, oid) = world_with_two_riders();
        w.rider_mut(to).expect("骑手在").online = false;
        assert_eq!(
            reassign(&mut w, oid, to, AssignMode::Offer).expect_err("离线的不该收到单"),
            ClaimError::RiderOffline
        );

        w.rider_mut(to).expect("骑手在").online = true;
        assert_eq!(
            reassign(&mut w, oid, from, AssignMode::Offer).expect_err("改派给自己不是改派"),
            ClaimError::SameRider
        );
        assert_eq!(w.stats.reassigns, 0, "失败的改派不计数");
    }

    /// 商家那边的出餐钟跟着**商家**走：原骑手已经等掉 9 分钟、还剩 3 分钟出餐，
    /// 新骑手到店时就只该再等 3 分钟，而不是从头再等一炉。
    #[test]
    fn reassign_carries_the_merchants_cook_clock_over() {
        let (mut w, _from, to, oid) = world_with_two_riders();
        {
            let held = &mut w.rider_mut(_from).expect("骑手在").held[0];
            held.set_leg(Phase::WaitingFood, 12);
            held.remaining_min = 3;
        }

        let out = reassign(&mut w, oid, to, AssignMode::Offer).expect("等餐中也能改派");
        assert_eq!(out.phase, Phase::WaitingFood);
        assert_eq!(
            w.order(oid).expect("订单在").prep_minutes,
            Some(3),
            "剩下的出餐时间要跟着单走，不能重置成整炉"
        );
    }

    /// 真人「人没到就点到店」在默认配置下要被拒；控制端放行后才生效。
    #[test]
    fn a_human_cannot_confirm_arrival_before_covering_the_leg() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        // 模拟骑手默认是 AI，这里改成真人——违规闸门只管真人。
        w.rider_mut(rid).expect("骑手在").kind = RiderKind::Human;

        let err = arrive_shop(&mut w, rid, oid).expect_err("路没走完不许点到店");
        assert_eq!(err, ClaimError::OffsiteOp);
        assert_eq!(err.code(), "OFFSITE_OP");
        assert_eq!(
            w.rider(rid).expect("骑手在").held[0].phase,
            Phase::ToShop,
            "被拒之后状态不能动"
        );

        // 控制端打开「允许真人违规操作」之后，同样的操作就能过。
        w.cfg.allow_rider_violation = true;
        arrive_shop(&mut w, rid, oid).expect("开了违规操作就该放行");
        assert_eq!(
            w.rider(rid).expect("骑手在").held[0].phase,
            Phase::WaitingFood
        );
    }

    /// 走到 85% 以上就算到了：倒计时取整不该让站在店门口的人点不了。
    #[test]
    fn being_nearly_there_is_not_a_violation() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            let h = &mut r.held[0];
            // 10 分钟的取餐腿只剩 1 分钟 = 走了 90%，站在店门口了。
            h.set_leg(Phase::ToShop, 10);
            h.remaining_min = 1;
        }
        arrive_shop(&mut w, rid, oid).expect("剩最后一小段不算违规");
    }

    /// 真实坐标已经落进取送半径，时间进度没走满也认「到了」。
    #[test]
    fn being_inside_the_arrive_radius_counts_as_arrived() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        let shop = w.order(oid).expect("单在").merchant_pos();
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            r.set_pos(shop);
        }
        arrive_shop(&mut w, rid, oid).expect("人已经站在店门口了");
    }

    /// 圈外照旧拒绝：半径不是给「人在别处」开后门。
    #[test]
    fn being_outside_the_arrive_radius_is_still_rejected() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        let shop = w.order(oid).expect("单在").merchant_pos();
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            // 往北挪 0.01 度 ≈ 1.1 公里，远在 100 米之外。
            r.set_pos(LatLng::new(shop.lat + 0.01, shop.lng));
        }
        assert_eq!(
            arrive_shop(&mut w, rid, oid).unwrap_err(),
            ClaimError::OffsiteOp
        );
    }

    /// 控制台填了出餐秒数的单，按**真实墙钟**出餐，不按模拟分钟。
    #[test]
    fn a_real_time_prep_order_finishes_on_the_wall_clock() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        let shop = w.order(oid).expect("单在").merchant_pos();
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            r.set_pos(shop);
        }
        if let Some(o) = w.order_mut(oid) {
            o.prep_seconds = Some(30);
        }
        w.wall_ms = 1_000;
        arrive_shop(&mut w, rid, oid).expect("人已经到店");

        // 第 29 秒：还在等。
        let mut evs = Vec::new();
        crate::sim::tick::pump_waiting(&mut w, 30_000, &mut evs);
        assert!(evs.is_empty(), "29 秒时不该出餐");
        assert_eq!(
            w.rider(rid).and_then(|r| r.held.first()).map(|h| h.phase),
            Some(Phase::WaitingFood)
        );

        // 第 30 秒：出餐上路。
        crate::sim::tick::pump_waiting(&mut w, 31_000, &mut evs);
        assert_eq!(
            w.rider(rid).and_then(|r| r.held.first()).map(|h| h.phase),
            Some(Phase::ToCustomer),
            "30 秒到了就该上路送货"
        );
        assert!(
            matches!(evs.first(), Some(SimEvent::OrderPickedUp { .. })),
            "要发一条取餐事件：{evs:?}"
        );
    }

    /// 半径配 0 = 关闭这条放行理由，回到只看时间进度。
    #[test]
    fn a_zero_radius_disables_the_distance_rule() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        let shop = w.order(oid).expect("单在").merchant_pos();
        w.cfg.arrive_radius_m = 0;
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            r.set_pos(shop);
        }
        assert_eq!(
            arrive_shop(&mut w, rid, oid).unwrap_err(),
            ClaimError::OffsiteOp
        );
    }

    /// AI 骑手不受这条约束：它们本来就按 tick 自己走到位。
    #[test]
    fn simulated_riders_are_not_gated_by_the_violation_switch() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        arrive_shop(&mut w, rid, oid).expect("AI 不该被真人违规开关挡住");
    }

    /// 真人还在路上就点「送达」：默认拒掉，放行后一步送到。
    #[test]
    fn a_human_cannot_deliver_before_reaching_the_customer() {
        let (mut w, rid, oid) = world_with_pending_assign(6);
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.kind = RiderKind::Human;
            r.held[0].set_leg(Phase::ToCustomer, 8);
        }
        w.order_mut(oid).expect("订单在").status = OrderStatus::PickedUp;

        assert_eq!(
            deliver(&mut w, rid, oid).expect_err("没到顾客不能点送达"),
            ClaimError::OffsiteOp
        );
        assert_eq!(
            w.order(oid).expect("订单在").status,
            OrderStatus::PickedUp,
            "被拒之后单子不能变成已送达"
        );

        w.cfg.allow_rider_violation = true;
        deliver(&mut w, rid, oid).expect("放行后可以一步送到");
        assert_eq!(w.order(oid).expect("订单在").status, OrderStatus::Delivered);
    }

    // ---- 经历：拒单 / 强制指派 / 送达接线 ----

    /// 拒掉一张还没接受的指派单 → 恰好一条 `Refused`。
    #[test]
    fn rejecting_a_pending_assign_writes_one_refused_episode() {
        let (mut w, rid, oid) = world_with_pending_assign(3);
        w.elapsed_min = 480;
        assert!(
            w.rider(rid).expect("骑手在").episodes().is_empty(),
            "派到手还不算经历，拒了才算"
        );

        reject_order(&mut w, rid, oid).expect("额度够，拒得掉");

        let eps = w.rider(rid).expect("骑手在").episodes();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].kind, EpisodeKind::Refused);
        assert_eq!(eps[0].order_id, Some(oid));
        assert_eq!(eps[0].at_min, 480);
        assert_eq!(eps[0].delta_cents, 0);
    }

    /// 强制单拒不掉：命令返回错误就说明没生效，不许留下 `Refused`。
    #[test]
    fn refusing_a_forced_assignment_leaves_no_episode() {
        let (mut w, rid) = one_rider(23);
        let oid = w.generate_order_batch(1)[0];
        assign_forced(&mut w, oid, rid, AssignMode::Forced).expect("能塞进去");
        let before = w.rider(rid).expect("骑手在").episodes().len();

        assert_eq!(
            reject_order(&mut w, rid, oid).expect_err("强制单拒不掉"),
            ClaimError::AssignForced
        );
        assert_eq!(
            w.rider(rid).expect("骑手在").episodes().len(),
            before,
            "没生效就不许记"
        );
    }

    /// 额度用尽时那一单根本拒不掉，不能记成一次成功的拒单。
    #[test]
    fn a_rejection_over_the_quota_leaves_no_episode() {
        let (mut w, rid, first) = world_with_pending_assign(1);
        reject_order(&mut w, rid, first).expect("第一次还在额度里");
        assert_eq!(w.rider(rid).expect("骑手在").episodes().len(), 1);

        // 额度用完之后平台又塞过来一张（现实里就是「已强制下线，单还在挂」）：
        // 手挂一张待确认的单，但这单没被标成强制。
        let second = w.generate_order_batch(1)[0];
        w.rider_mut(rid).expect("骑手在").assign_pending = Some(second);

        assert_eq!(
            reject_order(&mut w, rid, second).expect_err("额度满了"),
            ClaimError::RejectLimitReached
        );
        assert_eq!(
            w.rider(rid).expect("骑手在").episodes().len(),
            1,
            "被拒的拒单不算经历"
        );
    }

    /// 强制指派落地 → 恰好一条 `Forced`；同一单再塞一次失败，不再追加。
    #[test]
    fn a_forced_assignment_writes_one_forced_episode() {
        let (mut w, rid) = one_rider(31);
        let oid = w.generate_order_batch(1)[0];
        w.elapsed_min = 900;

        assign_forced(&mut w, oid, rid, AssignMode::Forced).expect("能强制指派");

        let eps = w.rider(rid).expect("骑手在").episodes();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].kind, EpisodeKind::Forced);
        assert_eq!(eps[0].order_id, Some(oid));
        assert_eq!(eps[0].at_min, 900);
        assert_eq!(eps[0].delta_cents, 0, "派单本身不产生流水");

        assert_eq!(
            assign_forced(&mut w, oid, rid, AssignMode::Forced).expect_err("同一单不能塞两次"),
            ClaimError::AlreadyClaimed
        );
        assert_eq!(
            w.rider(rid).expect("骑手在").episodes().len(),
            1,
            "失败的那次不许再记"
        );
    }

    /// 普通的「指派单」（`Offer`，骑手还能拒）不是强制，不该标成 `Forced`。
    #[test]
    fn a_plain_offer_assignment_writes_no_forced_episode() {
        let (w, rid, _oid) = world_with_pending_assign(3);
        assert!(w.rider(rid).expect("骑手在").episodes().is_empty());
    }

    /// 被强制下线的人收到的一切派单都是强制的：调用方传 `Offer` 也一样。
    #[test]
    fn an_offer_to_a_forced_offline_rider_counts_as_forced() {
        let (mut w, rid) = one_rider(37);
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.online = false;
            r.forced_offline = true;
        }
        let oid = w.generate_order_batch(1)[0];

        assign_forced(&mut w, oid, rid, AssignMode::Offer).expect("强制单还是塞得进");

        let eps = w.rider(rid).expect("骑手在").episodes();
        assert_eq!(eps.len(), 1);
        assert_eq!(
            eps[0].kind,
            EpisodeKind::Forced,
            "判的是生效值：`forced_offline` 会把 Offer 抬成 Forced"
        );
    }

    /// 送达走业务入口，恰好一条 `Delivered`，金额和账上一致。
    #[test]
    fn delivering_writes_one_delivered_episode() {
        let (mut w, rid, oid) = world_with_pending_assign(3);
        {
            let r = w.rider_mut(rid).expect("骑手在");
            r.held[0].set_leg(Phase::ArrivedCustomer, 1);
        }
        w.order_mut(oid).expect("订单在").status = OrderStatus::PickedUp;
        w.elapsed_min = 42;

        deliver(&mut w, rid, oid).expect("能送到");

        let r = w.rider(rid).expect("骑手在");
        let eps = r.episodes();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].kind, EpisodeKind::Delivered);
        assert_eq!(eps[0].order_id, Some(oid));
        assert_eq!(eps[0].at_min, 42);
        assert_eq!(eps[0].delta_cents, r.cash_cents, "经历金额 = 实际入账");
    }
}
