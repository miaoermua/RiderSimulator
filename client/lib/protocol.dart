/// 骑手端协议层。
///
/// 只做两件事：**定义固定字符串**、**把 JSON 解析成模型**。
/// 不改状态、不碰网络——这样它可以被单独单测。
///
/// 契约来源：`packages/protocol.json`。
/// 服务端权威实现：`server/src/net/protocol.rs`。
library;

/// 协议版本。与服务端不一致会被拒绝握手。
const String kProtocolVersion = '1.0';

/// 默认服务端地址。端口与 `login_link.dart` 的 `kDefaultPort` 是同一个。
const String kDefaultServerHost = '127.0.0.1';
const String kDefaultServerUrl = 'ws://$kDefaultServerHost:8080/ws';

/// 上行消息类型。
abstract final class Msg {
  static const hello = 'hello';
  static const resync = 'resync';
  static const ping = 'ping';
  static const claim = 'claim';
  static const reject = 'reject';

  /// 确认收下系统指派来的单（指派单在点「接受」之前一直挂着待确认标记）。
  static const acceptAssign = 'accept_assign';
  static const urge = 'urge';

  /// 报备（目前只有「商家出餐慢」）。报备不含加时，加时在出餐那一刻结算。
  static const reportIncident = 'report_incident';
  static const arriveShop = 'arrive_shop';
  static const arriveCustomer = 'arrive_customer';
  static const deliver = 'deliver';
  static const setOnline = 'set_online';
  static const setSpeedMode = 'set_speed_mode';

  /// 手机 GPS 上报，校准自己在模拟世界里的坐标（世界坐标系是 GCJ-02）。
  static const setPosition = 'set_position';
  static const changePassword = 'change_password';
  static const taskMessage = 'task_message';

  /// 订单会话（末端交付沟通）里打字说一句。**不要求订单挂任务**，
  /// 与绑在附加任务上的 [taskMessage] 是两回事。
  static const chatSay = 'chat_say';

  /// 订单会话里点一条预设话术。文本由服务端按枚举补全，客户端只发枚举名。
  static const chatPreset = 'chat_preset';
}

/// 下行事件名。前缀为传输层事件，其余直接来自服务端模拟事件。
abstract final class Ev {
  // 传输层
  static const welcome = 'welcome';
  static const snapshot = 'snapshot';
  static const ack = 'ack';
  static const error = 'error';
  static const pong = 'pong';
  static const serverInfo = 'server_info';

  // 模拟事件
  static const tick = 'tick';
  static const orderBroadcast = 'order_broadcast';
  static const orderClaimed = 'order_claimed';
  static const orderExpired = 'order_expired';

  /// 拒掉了一张待确认的指派单。只推给本人与控制端。
  static const assignRejected = 'assign_rejected';
  static const orderPickedUp = 'order_picked_up';

  /// 报备过的「商家出餐慢」在出餐时兑现：这单的承诺时限被延长了。
  static const orderExtended = 'order_extended';
  static const orderDelivered = 'order_delivered';
  static const riderStateChanged = 'rider_state_changed';
  static const riderFinance = 'rider_finance';
  static const weatherChanged = 'weather_changed';
  static const fineIssued = 'fine_issued';

  /// 活动定义变化（新建 / 上下架 / 删除）。
  static const activitiesChanged = 'activities_changed';

  /// 活动进度变化（又完成了一单）。只推给本人与控制端。
  static const activityProgress = 'activity_progress';

  /// 活动达成，奖金已自动入账。只推给本人与控制端。
  static const activityReward = 'activity_reward';

  /// 首页通知变了（烽火台改文字 / 清空）。全体可见。
  static const noticeChanged = 'notice_changed';
  static const configChanged = 'config_changed';
  static const aiDecision = 'ai_decision';
  static const taskMessage = 'task_message';

  /// 订单会话消息（末端交付沟通）。骑手与顾客说的话都走它，按 `order_id` 归并。
  static const chatMessage = 'chat_message';
  static const dayClosed = 'day_closed';
}

/// 错误码。**一律按 code 分支，不要匹配中文文案。**
abstract final class ErrCode {
  static const badRequest = 'BAD_REQUEST';
  static const frameTooLarge = 'FRAME_TOO_LARGE';
  static const helloRequired = 'HELLO_REQUIRED';
  static const protocolMismatch = 'PROTOCOL_MISMATCH';
  static const unauthorized = 'UNAUTHORIZED';

  /// 这个名字在烽火台还没建过号。
  static const noAccount = 'NO_ACCOUNT';

  /// 名字不在、或密码不对（登录时不做区分，防止被人拿去撞名字）。
  static const badCredentials = 'BAD_CREDENTIALS';
  static const notARider = 'NOT_A_RIDER';
  static const notAController = 'NOT_A_CONTROLLER';
  static const featureDisabled = 'FEATURE_DISABLED';
  static const noTask = 'NO_TASK';
  static const taskFinished = 'TASK_FINISHED';

  /// 服务端内部错误（`app.rs` 的兜底码）。
  static const internal = 'INTERNAL';

  static const orderNotFound = 'ORDER_NOT_FOUND';
  static const riderNotFound = 'RIDER_NOT_FOUND';
  static const alreadyClaimed = 'ALREADY_CLAIMED';
  static const orderExpired = 'ORDER_EXPIRED';
  static const riderOffline = 'RIDER_OFFLINE';
  static const riderFrozen = 'RIDER_FROZEN';
  static const riderInjured = 'RIDER_INJURED';
  static const ratingTooLow = 'RATING_TOO_LOW';
  static const heldLimitReached = 'HELD_LIMIT_REACHED';

  /// 当天已完成单量到上限。与 [heldLimitReached] 分开，提示不同。
  static const dailyLimitReached = 'DAILY_LIMIT_REACHED';
  static const backOrderDisabled = 'BACK_ORDER_DISABLED';
  static const backOrderDetourTooLong = 'BACK_ORDER_DETOUR_TOO_LONG';
  static const wrongPhase = 'WRONG_PHASE';
  static const notAssignedToYou = 'NOT_ASSIGNED_TO_YOU';

  /// 订单取货点超出骑手的派单范围（接口兜底，界面本不该出现这张单）。
  static const outOfRange = 'OUT_OF_RANGE';

  /// 人还没走到就点到店 / 到顾客，控制端没开「允许真人违规操作」。
  static const offsiteOp = 'OFFSITE_OP';

  /// 今日拒单额度已用尽，这张指派单拒不掉了。
  static const rejectLimitReached = 'REJECT_LIMIT_REACHED';

  /// 这是一张强制派单，本来就没有拒绝这个动作。
  static const assignForced = 'ASSIGN_FORCED';

  /// 今天已被强制下线（拒单额度用尽），不能再自己上线。
  static const forcedOffline = 'FORCED_OFFLINE';

  /// 世界不在实时档：真人骑手必须和现实时间对齐，模拟加速档只跑 AI。
  static const realtimeOnly = 'REALTIME_ONLY';

  /// 给用户看的短提示。未知码原样返回，方便发现契约漂移。
  static String humanize(String? code) => switch (code) {
        null || '' => '未知错误',
        alreadyClaimed => '手慢了，单被抢走了',
        orderExpired => '这单已经过期',
        ratingTooLow => '评分不够，抢不了这一档',
        heldLimitReached => '手上的单太多了',
        dailyLimitReached => '今日接单已达上限',
        outOfRange => '超出派单范围，看不到这单',
        internal => '服务端开小差了，请重试',
        riderOffline => '你先上线才能接单',
        riderFrozen => '账号被冻结了',
        riderInjured => '你受伤了，先歇会儿',
        wrongPhase => '当前状态不允许这个操作',
        notAssignedToYou => '这不是你的订单',
        offsiteOp => '还没到位置，等骑到再点',
        rejectLimitReached => '你今天拒绝已超出上限',
        assignForced => '强制派单不能拒绝',
        forcedOffline => '今天已被强制下线，明天再来',
        realtimeOnly => '当前是模拟档，真人只能在实时档上线',
        noTask => '这一单没有附加任务',
        taskFinished => '任务已经做完了',
        notARider => '观战者不能跑单',
        unauthorized => '令牌无效',
        noAccount => '这个名字还没在烽火台建号，找调度要二维码',
        badCredentials => '名字或密码不对',
        protocolMismatch => '客户端版本与服务端不一致',
        // 前面已经吃掉 null 与空串，到这里 code 必定非空。
        _ => code,
      };
}

/// 服务端下行的一帧：`{ "event": ..., "payload": ... }`。
class ServerFrame {
  const ServerFrame(this.event, this.payload);

  final String event;
  final Map<String, dynamic> payload;
}

/// 从原始 JSON 解析一帧。无法识别时返回 `null`（绝不抛）。
ServerFrame? parseFrame(Object? raw) {
  if (raw is! Map) return null;
  final event = raw['event'];
  if (event is! String || event.isEmpty) return null;
  final payload = raw['payload'];
  return ServerFrame(
    event,
    payload is Map ? Map<String, dynamic>.from(payload) : const {},
  );
}

// ---------------------------------------------------------------------------
// 安全取值：服务端字段可能因为角色被裁剪成 null，这里统一兜底。
// ---------------------------------------------------------------------------

int? optInt(Object? v) => v is num ? v.toInt() : null;
int reqInt(Object? v, [int fallback = 0]) => optInt(v) ?? fallback;
double? optDouble(Object? v) => v is num ? v.toDouble() : null;
double reqDouble(Object? v, [double fallback = 0]) => optDouble(v) ?? fallback;
bool reqBool(Object? v, [bool fallback = false]) => v is bool ? v : fallback;
String reqStr(Object? v, [String fallback = '']) => v is String ? v : fallback;

Map<String, dynamic> asMap(Object? v) =>
    v is Map ? Map<String, dynamic>.from(v) : const {};

List<T> listOf<T>(Object? v, T Function(Map<String, dynamic>) make) => v is List
    ? v.whereType<Map>().map((e) => make(Map<String, dynamic>.from(e))).toList()
    : const [];

/// 分 → 元，保留两位。
String yuan(int cents) {
  final sign = cents < 0 ? '-' : '';
  final abs = cents.abs();
  return '$sign${abs ~/ 100}.${(abs % 100).toString().padLeft(2, '0')}';
}

/// 分钟数 → `HH:MM`（当日 0:00 起算）。
String clockLabel(int minuteOfDay) {
  final m = minuteOfDay % 1440;
  return '${(m ~/ 60).toString().padLeft(2, '0')}:'
      '${(m % 60).toString().padLeft(2, '0')}';
}

// ---------------------------------------------------------------------------
// 模型
// ---------------------------------------------------------------------------

enum OrderStatus {
  pending,
  assigned,
  pickedUp,
  delivered,
  late,
  expired,
  cancelled;

  static OrderStatus parse(String raw) => switch (raw) {
        'pending' => pending,
        'assigned' => assigned,
        'picked_up' => pickedUp,
        'delivered' => delivered,
        'late' => late,
        'expired' => expired,
        'cancelled' => cancelled,
        _ => cancelled,
      };

  String get label => switch (this) {
        pending => '待抢',
        assigned => '已接单',
        pickedUp => '配送中',
        delivered => '已送达',
        late => '超时送达',
        expired => '已过期',
        cancelled => '已取消',
      };

  bool get isActive => this == pending || this == assigned || this == pickedUp;
}

enum OrderTier {
  normal,
  premium,
  express;

  static OrderTier parse(String raw) => switch (raw) {
        'premium' => premium,
        'express' => express,
        _ => normal,
      };

  String get label => switch (this) {
        normal => '普通',
        premium => '优质',
        express => '急单',
      };
}

enum RiderPhase {
  toShop,
  toCustomer;

  static RiderPhase? parse(Object? raw) => switch (raw) {
        'to_shop' => toShop,
        'to_customer' => toCustomer,
        _ => null,
      };

  String get label => this == toShop ? '去商家' : '去客户';
}

enum RiderKind {
  simulated,
  human;

  static RiderKind parse(String raw) => raw == 'human' ? human : simulated;

  String get label => this == human ? '真人' : 'AI';
}

enum SpeedMode {
  compliant,
  tolerant,
  unrestricted;

  static SpeedMode parse(String raw) => switch (raw) {
        'unrestricted' => unrestricted,
        'tolerant' => tolerant,
        _ => compliant,
      };

  String get label => switch (this) {
        compliant => '守规',
        tolerant => '轻微超速',
        unrestricted => '不限速',
      };

  /// 上行用的字符串。
  String get wire => switch (this) {
        compliant => 'compliant',
        tolerant => 'tolerant',
        unrestricted => 'unrestricted',
      };
}

class FeeView {
  const FeeView({
    required this.baseFeeCents,
    required this.distanceExtraCents,
    required this.rainBonusCents,
    required this.levelBonusCents,
    required this.surgeMultiplier,
    required this.commissionCents,
    required this.quotedFeeCents,
    required this.takehomeCents,
  });

  final int baseFeeCents;
  final int distanceExtraCents;
  final int rainBonusCents;
  final int levelBonusCents;
  final double surgeMultiplier;
  final int commissionCents;
  final int quotedFeeCents;
  final int takehomeCents;

  factory FeeView.fromJson(Map<String, dynamic> j) => FeeView(
        baseFeeCents: reqInt(j['base_fee_cents']),
        distanceExtraCents: reqInt(j['distance_extra_cents']),
        rainBonusCents: reqInt(j['rain_bonus_cents']),
        levelBonusCents: reqInt(j['level_bonus_cents']),
        surgeMultiplier: reqDouble(j['surge_multiplier'], 1),
        commissionCents: reqInt(j['commission_cents']),
        quotedFeeCents: reqInt(j['quoted_fee_cents']),
        takehomeCents: reqInt(j['takehome_cents']),
      );
}

/// 里程阶梯的一档。
class ConfigDistanceTier {
  const ConfigDistanceTier({required this.fromM, required this.cents});

  /// 距离下界（米）。本单距离取不超过它的最大档。
  final int fromM;

  /// 该档的总附加费（分）。
  final int cents;
}

/// 计价规则（服务端 `FeeView`）。
///
/// 与订单上的 [FeeView] 不是一回事：那个是**某一单**算出来的钱，
/// 这个是**规则本身**，控制台「计价」面板据此渲染并调整。
class ConfigFeeRules {
  const ConfigFeeRules({
    required this.baseFeeCents,
    required this.distanceTiers,
    required this.perKmOverCents,
    required this.levelBonusPerLevelCents,
    required this.surgeMultiplier,
    required this.maxRedispatchAttempts,
    required this.redispatchSurchargeStepCents,
  });

  /// 起步价（分），含第一档里程。
  final int baseFeeCents;
  final List<ConfigDistanceTier> distanceTiers;

  /// 超出最后一档后每公里单价（分/km）。
  final int perKmOverCents;

  /// 等级加成（分/级）。
  final int levelBonusPerLevelCents;
  final double surgeMultiplier;

  /// 订单重投上限与每次加价。
  final int maxRedispatchAttempts;
  final int redispatchSurchargeStepCents;

  factory ConfigFeeRules.fromJson(Map<String, dynamic> j) => ConfigFeeRules(
        baseFeeCents: reqInt(j['base_fee_cents']),
        distanceTiers: _tiers(j['distance_tiers']),
        perKmOverCents: reqInt(j['per_km_over_cents']),
        levelBonusPerLevelCents: reqInt(j['level_bonus_per_level_cents']),
        surgeMultiplier: reqDouble(j['surge_multiplier'], 1),
        maxRedispatchAttempts: reqInt(j['max_redispatch_attempts']),
        redispatchSurchargeStepCents:
            reqInt(j['redispatch_surcharge_step_cents']),
      );

  /// 阶梯是 `[[距离, 金额]]` 这样的**数组对**，不是对象数组，
  /// 所以走不了 `listOf`（它只收 Map）。
  static List<ConfigDistanceTier> _tiers(Object? v) {
    if (v is! List) return const [];
    return v.whereType<List>().map((e) {
      return ConfigDistanceTier(
        fromM: reqInt(e.isNotEmpty ? e[0] : null),
        cents: reqInt(e.length > 1 ? e[1] : null),
      );
    }).toList();
  }
}

class ExtraTaskView {
  const ExtraTaskView({
    required this.id,
    required this.name,
    required this.step,
    required this.done,
    required this.failed,
    required this.rewardCents,
    required this.penaltyCents,
  });

  final String id;
  final String name;
  final int step;
  final bool done;
  final bool failed;
  final int rewardCents;
  final int penaltyCents;

  factory ExtraTaskView.fromJson(Map<String, dynamic> j) => ExtraTaskView(
        id: reqStr(j['id']),
        name: reqStr(j['name']),
        step: reqInt(j['step']),
        done: reqBool(j['done']),
        failed: reqBool(j['failed']),
        rewardCents: reqInt(j['reward_cents']),
        penaltyCents: reqInt(j['penalty_cents']),
      );
}

class OrderView {
  const OrderView({
    required this.id,
    required this.merchantName,
    required this.merchantLat,
    required this.merchantLng,
    required this.customerName,
    required this.customerAddress,
    required this.remark,
    required this.customerLat,
    required this.customerLng,
    required this.distanceM,
    required this.promisedMinutes,
    required this.tier,
    required this.createdAtMin,
    required this.claimDeadlineMin,
    required this.pickedUpAtMin,
    required this.deliveredAtMin,
    required this.fee,
    required this.redispatchCount,
    required this.surchargeCents,
    required this.status,
    required this.assignedTo,
    required this.forced,
    required this.assignMode,
    required this.backOrder,
    required this.urgeCount,
    required this.prepMinutes,
    required this.task,
    this.recommended = false,
    this.onTheWayPct,
    this.samePickup = false,
    this.sameDropoff = false,
  });

  final int id;
  final String merchantName;
  final double merchantLat;
  final double merchantLng;
  final String customerName;
  final String customerAddress;
  final String remark;
  final double customerLat;
  final double customerLng;
  final int distanceM;
  final int promisedMinutes;
  final OrderTier tier;
  final int createdAtMin;
  final int claimDeadlineMin;
  final int? pickedUpAtMin;
  final int? deliveredAtMin;
  final FeeView fee;

  /// 退回大厅重投的次数：没人接、或骑手取消都会累加。
  final int redispatchCount;

  /// 重投叠加的调度补贴（分），全给骑手、不抽水。
  final int surchargeCents;
  final OrderStatus status;
  final int? assignedTo;
  final bool forced;

  /// 平台派单方式：`offer` = 指派单（可拒），`forced` = 强制派单（只能同意）。
  /// null = 不是平台派过来的（大厅抢的 / AI 派的）。
  final String? assignMode;
  final bool backOrder;
  final int urgeCount;
  final int? prepMinutes;
  final ExtraTaskView? task;

  /// 推荐单。**由服务端按"当前这个骑手"算**，同一张单别人看到的可能不是推荐。
  ///
  /// 只有大厅里的订单带这个标记（`active_orders` 上没有），缺字段时按 false 处理，
  /// 老服务端照常工作。
  final bool recommended;

  /// 顺路度（0~100 整数）。`null` = 算不出来——可能是没有配送中的单，
  /// 也可能是缺坐标。与「顺路度 0%」是两件事，界面要据此决定显不显示。
  ///
  /// 口径：额外绕行占这单直达里程的比例（球面直线距离，**不是道路路线**）。
  final int? onTheWayPct;

  /// 与手上某笔**配送中**订单同一个取货地点（同一家店）。
  final bool samePickup;

  /// 与手上某笔配送中订单同一个送货地点（50 米内视为同一处）。
  final bool sameDropoff;

  bool isMine(int? riderId) => riderId != null && assignedTo == riderId;

  /// 骑手实际看到的报价 = 计费规则报价 + 重投补贴。
  ///
  /// 直接读 `fee.quotedFeeCents` 会少算一截：订单没人接或被取消后会加价重投，
  /// 那部分补贴单独记在 `surchargeCents` 上，不计入 `fee`。
  int get effectiveQuotedCents => fee.quotedFeeCents + surchargeCents;

  /// 骑手实际到手 = 计费规则到手 + 重投补贴（补贴不抽水）。
  int get effectiveTakehomeCents => fee.takehomeCents + surchargeCents;

  /// 距离展示：`1.2km` / `860m`。
  String get distanceLabel => distanceM >= 1000
      ? '${(distanceM / 1000).toStringAsFixed(1)}km'
      : '${distanceM}m';

  factory OrderView.fromJson(Map<String, dynamic> j) {
    final task = j['task'];
    return OrderView(
      id: reqInt(j['id']),
      merchantName: reqStr(j['merchant_name']),
      merchantLat: reqDouble(j['merchant_lat']),
      merchantLng: reqDouble(j['merchant_lng']),
      customerName: reqStr(j['customer_name']),
      customerAddress: reqStr(j['customer_address']),
      remark: reqStr(j['remark']),
      customerLat: reqDouble(j['customer_lat']),
      customerLng: reqDouble(j['customer_lng']),
      distanceM: reqInt(j['distance_m']),
      promisedMinutes: reqInt(j['promised_minutes']),
      tier: OrderTier.parse(reqStr(j['tier'])),
      createdAtMin: reqInt(j['created_at_min']),
      claimDeadlineMin: reqInt(j['claim_deadline_min']),
      pickedUpAtMin: optInt(j['picked_up_at_min']),
      deliveredAtMin: optInt(j['delivered_at_min']),
      fee: FeeView.fromJson(asMap(j['fee'])),
      redispatchCount: reqInt(j['redispatch_count']),
      surchargeCents: reqInt(j['surcharge_cents']),
      status: OrderStatus.parse(reqStr(j['status'])),
      assignedTo: optInt(j['assigned_to']),
      forced: reqBool(j['forced']),
      assignMode:
          j['assign_mode'] is String ? j['assign_mode'] as String : null,
      backOrder: reqBool(j['back_order']),
      urgeCount: reqInt(j['urge_count']),
      prepMinutes: optInt(j['prep_minutes']),
      task: task is Map ? ExtraTaskView.fromJson(asMap(task)) : null,
      // 服务端只给大厅订单注入这四个字段；缺省值让旧服务端不受影响。
      recommended: reqBool(j['recommended']),
      onTheWayPct: optInt(j['on_the_way_pct']),
      samePickup: reqBool(j['same_pickup']),
      sameDropoff: reqBool(j['same_dropoff']),
    );
  }
}

/// 一个平台活动（公开信息）。
class ActivityView {
  const ActivityView({
    required this.id,
    required this.title,
    required this.targetOrders,
    required this.rewardCents,
    required this.active,
  });

  final int id;
  final String title;

  /// 目标单数。
  final int targetOrders;

  /// 奖金（分）。
  final int rewardCents;

  /// 是否在进行中。下架的活动不再累计，也不发奖。
  final bool active;

  factory ActivityView.fromJson(Map<String, dynamic> j) => ActivityView(
        id: reqInt(j['id']),
        title: reqStr(j['title']),
        targetOrders: reqInt(j['target_orders']),
        rewardCents: reqInt(j['reward_cents']),
        active: reqBool(j['active']),
      );
}

/// 首页通知：烽火台写的一条公告，全服同一份。
///
/// 只有一条（改了就覆盖），可以关联一个平台活动——点开时附带「我的进度」。
class NoticeView {
  const NoticeView({
    required this.title,
    required this.body,
    required this.activityId,
    required this.updatedAtMin,
  });

  final String title;
  final String body;

  /// 关联的活动 id。`null` = 和活动无关。
  final int? activityId;

  /// 最后一次修改的模拟分钟（自开局起算），只用于展示。
  final int updatedAtMin;

  factory NoticeView.fromJson(Map<String, dynamic> j) => NoticeView(
        title: reqStr(j['title']),
        body: reqStr(j['body']),
        activityId: optInt(j['activity_id']),
        updatedAtMin: reqInt(j['updated_at_min']),
      );
}

/// 我在某个活动上的进度。**只有本人 / 控制端拿得到**。
class ActivityProgressView {
  const ActivityProgressView({
    required this.activityId,
    required this.completed,
    required this.rewarded,
  });

  final int activityId;
  final int completed;

  /// 奖金是否已发（发过就只涨进度、不再发钱）。
  final bool rewarded;

  factory ActivityProgressView.fromJson(Map<String, dynamic> j) =>
      ActivityProgressView(
        activityId: reqInt(j['activity_id']),
        completed: reqInt(j['completed']),
        rewarded: reqBool(j['rewarded']),
      );
}

/// 骑手对外快照。收入字段只有本人 / 控制端才有值。
class RiderView {
  const RiderView({
    required this.id,
    required this.key,
    required this.name,
    required this.kind,
    required this.online,
    required this.injured,
    required this.frozen,
    required this.speedMode,
    required this.level,
    required this.rating,
    required this.completed,
    required this.rejectsToday,
    required this.forcedOffline,
    required this.held,
    required this.heldCap,
    required this.phase,
    required this.lat,
    required this.lng,
    required this.hourlyWageCents,
    required this.takehomeCents,
    required this.cashCents,
    required this.finesCents,
    required this.activities,
  });

  final int id;
  final String key;
  final String name;
  final RiderKind kind;
  final bool online;
  final bool injured;
  final bool frozen;
  final SpeedMode speedMode;
  final int level;
  final double rating;
  final int completed;

  /// 今日已用掉的拒单次数（配合 [ConfigView.maxRejectsPerDay] 显示额度）。
  final int rejectsToday;

  /// 今天因拒单额度用尽被强制下线：不能自己再上线，日结才解封。
  final bool forcedOffline;
  final List<int> held;

  /// 服务端算好的**生效**背单上限（已含策略覆盖，可能是 0）。
  ///
  /// `null` = 对端没下发这个字段（老版本服务端），此时界面回退到
  /// `ConfigView.backorderMax`。
  final int? heldCap;

  final RiderPhase? phase;
  final double lat;
  final double lng;

  final int? hourlyWageCents;
  final int? takehomeCents;
  final int? cashCents;
  final int? finesCents;

  /// 活动进度。公开版为空数组（别人的进度不关你的事）。
  final List<ActivityProgressView> activities;

  bool get hasFinance => takehomeCents != null;

  /// 我在某个活动上跑了几单。没参加过返回 `null`。
  ActivityProgressView? progressOf(int activityId) {
    for (final p in activities) {
      if (p.activityId == activityId) return p;
    }
    return null;
  }

  factory RiderView.fromJson(Map<String, dynamic> j) => RiderView(
        id: reqInt(j['id']),
        key: reqStr(j['key']),
        name: reqStr(j['name']),
        kind: RiderKind.parse(reqStr(j['kind'])),
        online: reqBool(j['online']),
        injured: reqBool(j['injured']),
        frozen: reqBool(j['frozen']),
        speedMode: SpeedMode.parse(reqStr(j['speed_mode'])),
        level: reqInt(j['level']),
        rating: reqDouble(j['rating']),
        completed: reqInt(j['completed']),
        rejectsToday: reqInt(j['rejects_today']),
        forcedOffline: reqBool(j['forced_offline']),
        held: j['held'] is List
            ? (j['held'] as List)
                .whereType<num>()
                .map((e) => e.toInt())
                .toList()
            : const [],
        heldCap: optInt(j['held_cap']),
        phase: RiderPhase.parse(j['phase']),
        lat: reqDouble(j['lat']),
        lng: reqDouble(j['lng']),
        hourlyWageCents: optInt(j['hourly_wage_cents']),
        takehomeCents: optInt(j['takehome_cents']),
        cashCents: optInt(j['cash_cents']),
        finesCents: optInt(j['fines_cents']),
        activities: listOf(j['activities'], ActivityProgressView.fromJson),
      );
}

/// 生效背单上限：快照里的 `held_cap`（服务端已算入策略覆盖）优先，
/// 老服务端没这个字段时退回配置值。`me == null` 时返回 `null`。
int? effectiveHeldCap(RiderView? me, int configMax) =>
    me == null ? null : (me.heldCap ?? configMax);

/// 手上单量是否已达生效上限。**只是展示判定**，能不能接单由服务端说了算。
/// 上限为 0 也算满载（只能把手上的送完）。
bool riderAtCapacity(RiderView? me, int configMax) {
  final cap = effectiveHeldCap(me, configMax);
  if (me == null || cap == null) return false;
  return me.held.length >= cap;
}

/// 「手上/上限」展示串，例如 `2/3`；上限未知时只显示手上有几单。
String heldCapacityLabel(RiderView? me, int configMax) {
  if (me == null) return '--';
  final cap = effectiveHeldCap(me, configMax);
  return cap == null ? '${me.held.length}' : '${me.held.length}/$cap';
}

class MerchantView {
  const MerchantView({
    required this.id,
    required this.name,
    required this.address,
    required this.rating,
    required this.signature,
    required this.avgPrepMin,
    required this.lat,
    required this.lng,
  });

  final int id;
  final String name;
  final String address;
  final double rating;
  final String signature;
  final int avgPrepMin;
  final double lat;
  final double lng;

  factory MerchantView.fromJson(Map<String, dynamic> j) => MerchantView(
        id: reqInt(j['id']),
        name: reqStr(j['name']),
        address: reqStr(j['address']),
        rating: reqDouble(j['rating']),
        signature: reqStr(j['signature']),
        avgPrepMin: reqInt(j['avg_prep_min']),
        lat: reqDouble(j['lat']),
        lng: reqDouble(j['lng']),
      );
}

/// 下发坐标的坐标系。
///
/// 服务端内部**始终**是 GCJ-02（高德 geocode / route 只吃这个），
/// 只在下发快照与事件时按配置转换（见服务端 `sim::geo::to_coord_system`）。
/// 所以客户端拿到哪套坐标，就得配哪套底图——混用会整体偏移几百米。
enum CoordSystem {
  gcj02,
  wgs84;

  static CoordSystem parse(String raw) => raw == 'wgs84' ? wgs84 : gcj02;

  String get wire => switch (this) {
        CoordSystem.gcj02 => 'gcj02',
        CoordSystem.wgs84 => 'wgs84',
      };

  String get label => switch (this) {
        CoordSystem.gcj02 => 'GCJ-02',
        CoordSystem.wgs84 => 'WGS-84',
      };
}

class ConfigView {
  const ConfigView({
    required this.speedMultiplier,
    required this.paused,
    required this.tickIntervalMs,
    required this.commissionRate,
    required this.claimWindowSecs,
    required this.allowSpeeding,
    required this.allowUnrestricted,
    required this.backorderEnabled,
    required this.backorderMax,
    required this.maxOrdersPerDay,
    required this.maxRejectsPerDay,
    required this.isPeak,
    required this.surgeMultiplier,
    required this.coordSystem,
    required this.fee,
    required this.insurancePerDayCents,
    required this.arriveRadiusM,
  });

  final int speedMultiplier;
  final bool paused;
  final int tickIntervalMs;
  final double commissionRate;
  final int claimWindowSecs;
  final bool allowSpeeding;
  final bool allowUnrestricted;
  final bool backorderEnabled;
  final int backorderMax;
  final int maxOrdersPerDay;

  /// 每日拒单额度。**0 = 不限**。
  final int maxRejectsPerDay;
  final bool isPeak;
  final double surgeMultiplier;

  /// 下发坐标的坐标系。地图底图必须跟着它走，否则点位整体偏几百米。
  final CoordSystem coordSystem;

  /// 计价规则（单价系统）。过去这里只有一个 `base_fee_cents`，
  /// 起步价以外的里程、等级、重投补贴都拿不到。
  final ConfigFeeRules fee;
  final int insurancePerDayCents;

  /// 取送半径（米）：真实坐标进圈就能点到店 / 送达，0 = 关闭。
  final int arriveRadiusM;

  factory ConfigView.fromJson(Map<String, dynamic> j) => ConfigView(
        speedMultiplier: reqInt(j['speed_multiplier'], 1),
        paused: reqBool(j['paused']),
        tickIntervalMs: reqInt(j['tick_interval_ms'], 1000),
        commissionRate: reqDouble(j['commission_rate']),
        claimWindowSecs: reqInt(j['claim_window_secs']),
        allowSpeeding: reqBool(j['allow_speeding']),
        allowUnrestricted: reqBool(j['allow_unrestricted']),
        backorderEnabled: reqBool(j['backorder_enabled']),
        backorderMax: reqInt(j['backorder_max']),
        maxOrdersPerDay: reqInt(j['max_orders_per_day']),
        maxRejectsPerDay: reqInt(j['max_rejects_per_day']),
        isPeak: reqBool(j['is_peak']),
        surgeMultiplier: reqDouble(j['surge_multiplier'], 1),
        coordSystem: CoordSystem.parse(reqStr(j['coord_system'], 'gcj02')),
        fee: ConfigFeeRules.fromJson(asMap(j['fee'])),
        insurancePerDayCents: reqInt(j['insurance_per_day_cents']),
        arriveRadiusM: reqInt(j['arrive_radius_m'], 100),
      );
}

class DayLedgerView {
  const DayLedgerView({
    required this.riderId,
    required this.key,
    required this.name,
    required this.takehomeCents,
    required this.grossCents,
    required this.finesCents,
    required this.completed,
    required this.lateCount,
    required this.onlineMinutes,
    required this.hourlyWageCents,
    required this.rating,
    required this.debtCents,
  });

  final int riderId;
  final String key;
  final String name;
  final int takehomeCents;
  final int grossCents;
  final int finesCents;
  final int completed;
  final int lateCount;
  final int onlineMinutes;
  final int hourlyWageCents;
  final double rating;
  final int debtCents;

  factory DayLedgerView.fromJson(Map<String, dynamic> j) => DayLedgerView(
        riderId: reqInt(j['rider_id']),
        key: reqStr(j['key']),
        name: reqStr(j['name']),
        takehomeCents: reqInt(j['takehome_cents']),
        grossCents: reqInt(j['gross_cents']),
        finesCents: reqInt(j['fines_cents']),
        completed: reqInt(j['completed']),
        lateCount: reqInt(j['late_count']),
        onlineMinutes: reqInt(j['online_minutes']),
        hourlyWageCents: reqInt(j['hourly_wage_cents']),
        rating: reqDouble(j['rating']),
        debtCents: reqInt(j['debt_cents']),
      );
}

/// 断线重连 / 首连时下发的全量快照。
class Snapshot {
  const Snapshot({
    required this.day,
    required this.simMinute,
    required this.elapsedMin,
    required this.weather,
    required this.weatherLabel,
    required this.weatherSpeedFactor,
    required this.rainBonusCents,
    required this.config,
    required this.riders,
    required this.hall,
    required this.activeOrders,
    required this.merchants,
    required this.lastDayLedgers,
    required this.claimWindowMs,
    required this.activities,
    required this.notice,
  });

  final int day;
  final int simMinute;
  final int elapsedMin;
  final String weather;
  final String weatherLabel;
  final double weatherSpeedFactor;
  final int rainBonusCents;
  final ConfigView config;
  final List<RiderView> riders;
  final List<OrderView> hall;
  final List<OrderView> activeOrders;
  final List<MerchantView> merchants;
  final List<DayLedgerView> lastDayLedgers;
  final int claimWindowMs;

  /// 平台活动（含已下架的，展示时自己过滤 [ActivityView.active]）。
  final List<ActivityView> activities;

  /// 首页通知。`null` = 烽火台没写（首页不显示条子）。
  final NoticeView? notice;

  factory Snapshot.fromJson(Map<String, dynamic> j) => Snapshot(
        day: reqInt(j['day'], 1),
        simMinute: reqInt(j['sim_minute']),
        elapsedMin: reqInt(j['elapsed_min']),
        weather: reqStr(j['weather']),
        weatherLabel: reqStr(j['weather_label']),
        weatherSpeedFactor: reqDouble(j['weather_speed_factor'], 1),
        rainBonusCents: reqInt(j['rain_bonus_cents']),
        config: ConfigView.fromJson(asMap(j['config'])),
        riders: listOf(j['riders'], RiderView.fromJson),
        hall: listOf(j['hall'], OrderView.fromJson),
        activeOrders: listOf(j['active_orders'], OrderView.fromJson),
        merchants: listOf(j['merchants'], MerchantView.fromJson),
        lastDayLedgers: listOf(j['last_day_ledgers'], DayLedgerView.fromJson),
        claimWindowMs: reqInt(j['claim_window_ms'], 5000),
        activities: listOf(j['activities'], ActivityView.fromJson),
        notice:
            j['notice'] is Map ? NoticeView.fromJson(asMap(j['notice'])) : null,
      );
}

/// 握手成功时下发的 welcome。
class Welcome {
  const Welcome({
    required this.role,
    required this.riderId,
    required this.riderKey,
    required this.tickIntervalMs,
    required this.serverMinute,
    required this.snapshot,
  });

  final String role;
  final int? riderId;
  final String? riderKey;
  final int tickIntervalMs;
  final int serverMinute;
  final Snapshot snapshot;

  factory Welcome.fromJson(Map<String, dynamic> j) => Welcome(
        role: reqStr(j['role'], 'spectator'),
        riderId: optInt(j['rider_id']),
        riderKey: j['rider_key'] is String ? j['rider_key'] as String : null,
        tickIntervalMs: reqInt(j['tick_interval_ms'], 1000),
        serverMinute: reqInt(j['server_minute']),
        snapshot: Snapshot.fromJson(asMap(j['snapshot'])),
      );
}

/// 通用应答。
class Ack {
  const Ack({
    required this.action,
    required this.ok,
    required this.code,
    required this.message,
    required this.data,
  });

  final String action;
  final bool ok;
  final String? code;
  final String? message;
  final Map<String, dynamic> data;

  factory Ack.fromJson(Map<String, dynamic> j) => Ack(
        action: reqStr(j['action']),
        ok: reqBool(j['ok']),
        code: j['code'] is String ? j['code'] as String : null,
        message: j['message'] is String ? j['message'] as String : null,
        data: asMap(j['data']),
      );
}

/// 任务对话里的一句话。
class TaskLine {
  const TaskLine({
    required this.from,
    required this.text,
    required this.step,
    this.at = '',
    this.atMin = 0,
  });

  final String from; // rider | customer | system
  final String text;
  final int step;

  /// 展示用时间戳（`HH:MM`）。服务端不给任务消息打时间，收到时本地补。
  final String at;
  final int atMin;

  bool get isMe => from == 'rider';
}

/// 骑手端的**预设话术**。
///
/// 文本在服务端补全，客户端只发 [wire]。这样「骑手说了什么」永远可审计
/// （没人能把任意字符串伪装成"预设"），也不会因为客户端版本不同冒出两套话术。
enum ChatPreset {
  leaveAtDoor('leave_at_door', '放门口'),
  leaveAtDesk('leave_at_desk', '放前台'),
  handToMe('hand_to_me', '当面交付'),
  callMe('call_me', '电话联系'),
  sorryLate('sorry_late', '抱歉晚了'),
  reportDamage('report_damage', '餐品有损');

  const ChatPreset(this.wire, this.label);

  /// 发给服务端的枚举名。
  final String wire;

  /// 按钮上的短标签。**顺序即展示顺序**，与服务端 `ChatPreset::ALL` 对齐。
  final String label;
}

/// 订单会话里的一句话（末端交付沟通）。
///
/// 与 [TaskLine] 分开：那条绑在附加任务上，这条是**订单级**的，
/// 末端窗口里任何一单都可能有。
class ChatLine {
  const ChatLine({
    required this.from,
    required this.text,
    required this.kind,
    required this.at,
    required this.atMin,
    this.compensationCents = 0,
    this.fault = 'none',
  });

  factory ChatLine.fromJson(Map<String, dynamic> j) {
    // 服务端只给当日分钟数，时间戳在这儿拼——它纯展示，不该占协议字段。
    final m = reqInt(j['sim_minute']);
    final hh = (m ~/ 60).toString().padLeft(2, '0');
    final mm = (m % 60).toString().padLeft(2, '0');
    return ChatLine(
      from: reqStr(j['from'], 'customer'),
      text: reqStr(j['text']),
      kind: reqStr(j['kind'], 'free'),
      at: '$hh:$mm',
      atMin: m,
      compensationCents: reqInt(j['compensation_cents']),
      fault: reqStr(j['fault'], 'none'),
    );
  }

  final String from; // rider | customer | system
  final String text;

  /// `preset` | `free` | `reply` | `ruling`。前端据此换头像 / 配色。
  final String kind;

  /// 展示用的时间戳（`HH:MM`）。由 UI 侧补，服务端只给 `sim_minute`。
  final String at;

  /// 同一条消息的当日分钟数。与任务消息混排时按它排序。
  final int atMin;

  /// 这条消息带来的赔付（分）。`0` = 无经济后果。
  final int compensationCents;

  /// 责任方：`rider` | `merchant` | `none`。钱从谁身上出由它决定。
  final String fault;

  bool get isMe => from == 'rider';

  /// 有经济后果的消息要显眼——骑手得立刻知道这单被扣了钱。
  bool get isCostly => compensationCents > 0;
}

/// 「在线对话」时间线上的一条。
///
/// 服务端把**订单会话**与**附加任务对话**分成两条通道（后者要判定进度），
/// 但骑手眼里只有「跟这单的人说话」。手机端把它们按到达顺序混排成一条，
/// 任务消息带 [isTask] 标记；输入框按「有没有未完成的任务」自动选通道。
class ChatEntry {
  const ChatEntry({
    required this.from,
    required this.text,
    required this.kind,
    required this.at,
    required this.atMin,
    this.isTask = false,
    this.compensationCents = 0,
    this.fault = 'none',
  });

  factory ChatEntry.ofChat(ChatLine line) => ChatEntry(
        from: line.from,
        text: line.text,
        kind: line.kind,
        at: line.at,
        atMin: line.atMin,
        compensationCents: line.compensationCents,
        fault: line.fault,
      );

  factory ChatEntry.ofTask(TaskLine line) => ChatEntry(
        from: line.from,
        text: line.text,
        kind: 'task',
        at: line.at,
        atMin: line.atMin,
        isTask: true,
      );

  final String from; // rider | customer | system
  final String text;
  final String kind;
  final String at;
  final int atMin;

  /// 来自附加任务对话（会推进任务进度），UI 上要打「任务」标记。
  final bool isTask;

  final int compensationCents;
  final String fault;

  bool get isMe => from == 'rider';
  bool get isCostly => compensationCents > 0;
}
