import { Alert, Empty, InputNumber, Slider, Typography } from "antd";
import { useIsControl, useStore } from "../hooks";
import { SubGroup, Row, SwitchRow } from "./SettingsRows";
import { store, yuan } from "../store";

/**
 * 平台设置：计价、派单范围、抢单与背单、骑行与到店、抽成策略。
 *
 * 这里放的全是**平台怎么订规矩**——给多少钱、能接多远、限速多少、抽几成。
 * 它原先是大类「基础设置」下的一节，现在独立成页：改定价是运营动作，
 * 和「天气 / 种子 / 停机」这种环境开关不是同一件事，混在一页里要滑很久。
 *
 * 与大类的边界：**能直接改变骑手收入与环境判定**的在这里；
 * **只影响世界怎么转**（时钟、天气、种子）的留在基础设置。
 */
export function PlatformSettingsPanel() {
  const snap = useStore((s) => s.snap);
  const isControl = useIsControl();

  if (!snap) return <Empty style={{ marginTop: 48 }} description="等待快照…" />;
  const c = snap.config;

  return (
    <div className="console-scroll">
      {!isControl && (
        <Alert
          type="warning"
          showIcon
          message="当前是观战身份，设置只读。"
          style={{ marginBottom: 16 }}
        />
      )}

      {/* 单价的账要能对得起来：给的（起步 + 里程 + 加成）、乘的（高峰）、
          抽的（平台），一样一行摊开。只留一个「抽水」滑块等于把另外三样藏了。 */}
      <SubGroup title="计价" />
      <Row label="起步价" hint="含第一档里程；单位：元">
        <InputNumber
          min={0}
          max={20}
          step={0.5}
          disabled={!isControl}
          value={money(c.fee.base_fee_cents)}
          onChange={(v) => store.send("set_config", { base_fee_cents: toCents(v) })}
        />
      </Row>
      {/* 这一行右边不是控件而是一整句话（阶梯全貌有好几档），
          所以走 `stack` 给整行宽度——挤在两栏的右半边里只会换行成一片。 */}
      <Row label="里程阶梯" hint="整段总价，不是每段累加；区间左闭右开" stack>
        <Typography.Text type="secondary">
          {tierRanges(c.fee.distance_tiers, c.fee.per_km_over_cents)}
        </Typography.Text>
      </Row>
      <Row label="超出后每公里" hint="超出最后一档的单价；单位：元/km">
        <InputNumber
          min={0}
          max={10}
          step={0.1}
          disabled={!isControl}
          value={money(c.fee.per_km_over_cents)}
          onChange={(v) => store.send("set_config", { per_km_over_cents: toCents(v) })}
        />
      </Row>
      <Row label="等级加成" hint="每升一级多给的配送费；单位：元/级">
        <InputNumber
          min={0}
          max={5}
          step={0.1}
          disabled={!isControl}
          value={money(c.fee.level_bonus_per_level_cents)}
          onChange={(v) => store.send("set_config", { level_bonus_per_level_cents: toCents(v) })}
        />
      </Row>
      <Row label="平台抽水" hint="0%~30%，只抽配送费，不抽雨补与重投补贴">
        <Slider
          style={{ width: 160 }}
          min={0}
          max={30}
          value={Math.round(c.commission_rate * 100)}
          disabled={!isControl}
          onChangeComplete={(v) => store.send("set_commission_rate", { rate: v / 100 })}
        />
      </Row>
      <Row label="当前高峰系数">
        <Typography.Text type="secondary">×{c.fee.surge_multiplier.toFixed(2)}</Typography.Text>
      </Row>
      <Row label="重投补贴" hint="没人接或骑手取消时加价重投，加满上限才流单">
        <Typography.Text type="secondary">
          每次 +¥{yuan(c.fee.redispatch_surcharge_step_cents)}，最多重投{" "}
          {c.fee.max_redispatch_attempts} 次
        </Typography.Text>
      </Row>

      <SubGroup title="派单范围" />
      {/* 派单范围：圆心是骑手**当前有效定位**，判的是「骑手 → 订单取货点」。
          等于半径算通过、超过才拒；骑手没有新鲜定位时大厅直接为空。
          上下限来自服务端 `sim::dispatch`（1~500），后台这里只是把它显出来——
          越界值服务端会拒（返回 400），不会静默改成边界值。 */}
      <Row label="派单范围半径（km）" hint="骑手只能看到取货点在此半径内的待抢单；1~500">
        <InputNumber
          min={1}
          max={500}
          step={10}
          addonAfter="km"
          disabled={!isControl}
          value={c.dispatch_radius_km}
          onChange={(v) => v != null && store.send("set_config", { dispatch_radius_km: v })}
        />
      </Row>
      {/* 推荐概率：只管"被标推荐"的概率，与订单是否被接单无关。
          0 = 关掉推荐标签；100 = 大厅里每张都标。服务端同样严格校验（>100 报错）。 */}
      <Row
        label="推荐单概率（%）"
        hint="订单被标上「推荐」的概率，不是被接单的概率；0 = 关闭"
      >
        <InputNumber
          min={0}
          max={100}
          step={10}
          addonAfter="%"
          disabled={!isControl}
          value={c.recommend_percent}
          onChange={(v) => v != null && store.send("set_config", { recommend_percent: v })}
        />
      </Row>
      {/* 压单：新单先在后台压一会儿再进大厅，等同一带的单攒到能合并。
          代价是骑手等得更久，收益是合并后单均成本更低（单价被摊薄）。
          0 = 关闭。上限 60 分钟，再长就会先超时再上市。 */}
      <Row
        label="压单时长（分钟）"
        hint="新单先在后台压这么久再进大厅，等合并单一起送；0 = 不压单。改配置只影响新单"
      >
        <InputNumber
          min={0}
          max={60}
          step={1}
          addonAfter="分"
          disabled={!isControl}
          value={c.hold_minutes}
          onChange={(v) => v != null && store.send("set_config", { hold_minutes: v })}
        />
      </Row>

      <SubGroup title="抢单与背单" />
      <Row label="抢单窗口（秒）">
        <InputNumber
          min={1}
          max={10}
          disabled={!isControl}
          value={c.claim_window_secs}
          onChange={(v) => v != null && store.send("set_config", { claim_window_secs: v })}
        />
      </Row>
      <Row label="背单上限">
        <InputNumber
          min={1}
          max={5}
          disabled={!isControl}
          value={c.backorder_max}
          onChange={(v) => v != null && store.send("set_config", { backorder_max: v })}
        />
      </Row>
      <SwitchRow
        label="允许背单"
        hint="顺路时可以同时揣多单"
        value={c.backorder_enabled}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { backorder_enabled: v })}
      />
      <Row label="每日拒单上限" hint="0 = 不限；拒完额度后系统塞来的指派单也拒不掉">
        <InputNumber
          min={0}
          max={999}
          disabled={!isControl}
          value={c.max_rejects_per_day}
          onChange={(v) => store.send("set_config", { max_rejects_per_day: Math.max(0, v ?? 0) })}
        />
      </Row>

      <SubGroup title="骑行与到店" />
      <SwitchRow
        label="允许超速"
        hint="骑手可切到 45km/h 档"
        value={c.allow_speeding}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { allow_speeding: v })}
      />
      <SwitchRow
        label="允许解除限速"
        hint="关闭时已在该档的骑手会被降回合规"
        value={c.allow_unrestricted}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { allow_unrestricted: v })}
      />
      <SwitchRow
        label="允许真人违规操作"
        hint="打开后真人骑手可以人没到就点「到店 / 已送达」；关掉则必须骑到位置"
        value={c.allow_rider_violation}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { allow_rider_violation: v })}
      />
      <Row
        label="取送半径（米）"
        hint="真人坐标进圈就能点到店 / 送达；0 = 关闭。与上面的违规开关互不影响"
      >
        <InputNumber
          min={0}
          max={2000}
          step={10}
          disabled={!isControl}
          value={c.arrive_radius_m}
          onChange={(v) => v != null && store.send("set_config", { arrive_radius_m: v })}
        />
      </Row>

      <SubGroup title="报备" />
      {/* 报备 = 骑手在店里等餐时上报「商家出餐慢」。报备本身不改时限，
          出餐那一刻才结算：补的分钟数 = 实际等餐分钟 × 这个倍率。
          1.0 = 等多久补多久；往上加是给久等的安抚。 */}
      <Row
        label="报备加时倍率"
        hint={`骑手报「商家出餐慢」后，出餐时按「实际等餐分钟 × ${c.report_slow_multiplier.toFixed(
          1,
        )}」补承诺时限；1.0 = 等多久补多久`}
      >
        <Slider
          style={{ width: 160 }}
          min={100}
          max={500}
          step={10}
          value={Math.round(c.report_slow_multiplier * 100)}
          disabled={!isControl}
          onChangeComplete={(v) =>
            store.send("set_config", { report_slow_multiplier: v / 100 })
          }
        />
        <Typography.Text type="secondary">
          ×{c.report_slow_multiplier.toFixed(1)}
        </Typography.Text>
      </Row>

      <SubGroup title="抽成策略" />
      <SwitchRow
        label="歧视性抽水"
        hint="按骑手画像差别抽成"
        value={c.discriminative_commission}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { discriminative_commission: v })}
      />
      <SwitchRow
        label="给骑手显示期望值"
        value={c.show_expected_value}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { show_expected_value: v })}
      />
    </div>
  );
}

/** 计费项协议用「分」，界面用「元」，来回都得过一手。 */
function money(cents: number): number {
  return cents / 100;
}

function toCents(yuanValue: number | null): number {
  return Math.max(0, Math.round((yuanValue ?? 0) * 100));
}

/**
 * 把里程阶梯念成「几公里到几公里加多少钱」。
 *
 * 三处必须和 `economy::distance_extra_cents` 对齐，否则界面会说谎：
 *
 * 1. **区间是左闭右开**。门槛值算进高档，所以 1.5km 整就该是 +¥1.00，
 *    念成「<1.5km 不加价 · 1.5~3.0km」正好对；用 `<1.5km` 而非 `≤1.5km`
 *    就会让人以为 1.5km 不加价。
 *
 * 2. **加价未变的相邻档可以合并**，但**末档不能合并掉上界**。
 *    默认配置 `(5000,350) (8000,350)`：8km 是「超出后按每公里叠加」的分界，
 *    合并成一句「5.0km 起 +¥3.50」会让人以为 8km 之后也是 3.50 平的——
 *    实际 8.5km 是 3.80，10km 是 4.70。所以末档一律带上界，
 *    把「超出后每公里」交给下一行那个输入框说。
 *
 * 3. **首档之前不是 0**，除非首档门槛就是 0。默认首档 1500m 表示
 *    「1.5km 以内不加里程费」，但起步价本身另算，不能混为一谈。
 */
function tierRanges(tiers: [number, number][], perKmCents: number): string {
  if (tiers.length === 0) return "—";
  const km = (m: number) => (m / 1000).toFixed(1);
  const yuanOf = (c: number) => (c / 100).toFixed(2);

  // 合并加价相同的相邻档，但**永远保留最后一档**——它带着「超出后叠加」的分界。
  const steps: Array<[number, number]> = [];
  for (const [m, cents] of tiers) {
    const prev = steps[steps.length - 1];
    const isLast = m === tiers[tiers.length - 1][0];
    if (prev && prev[1] === cents && !isLast) continue;
    steps.push([m, cents]);
  }

  const parts: string[] = [`≤${km(steps[0][0])}km 不加`];
  steps.forEach(([m, cents], i) => {
    const next = steps[i + 1];
    parts.push(
      next
        ? `${km(m)}~${km(next[0])}km +¥${yuanOf(cents)}`
        : `>${km(m)}km +¥${yuanOf(cents)}`,
    );
  });
  // 末档之上还有每公里叠加，说清楚它从哪儿开始，别让人按平价理解。
  if (perKmCents > 0) {
    parts.push(`超出部分 ¥${(perKmCents / 100).toFixed(2)}/km`);
  }
  return parts.join(" · ");
}
