import { useEffect, useRef, useState } from "react";
import {
  Alert,
  App as AntApp,
  Button,
  Empty,
  Input,
  InputNumber,
  Slider,
  Space,
  Typography,
} from "antd";
import { useIsControl, useStore } from "../hooks";
import { Row, SubGroup, SwitchRow } from "./SettingsRows";
import { store } from "../store";

/**
 * 算法决策：**纯本地计算**的那一半。
 *
 * 这里是「不调用大模型也会发生」的一切——顺路单怎么合、一轮吃几单、事故判不判、
 * 情绪掉不掉、AI 骑手叫什么名字。没有配额、不看 Key，改完下一个 tick 就算数。
 *
 * 与「AI 决策」是**降级关系**，不是二选一：没配 Key、或「LLM 战术大脑」没打开时，
 * AI 骑手就按这里的规则跑；打开了也只是把判断交给 LLM，这套规则仍然是兜底。
 * 所以这一页永远有效，不是「关掉 AI 才能用」的备用设置。
 */
export function AlgorithmSettingsPanel() {
  const snap = useStore((s) => s.snap);
  const isControl = useIsControl();
  const { message } = AntApp.useApp();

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

      <SubGroup title="派单算法" />
      <Row label="AI 骑手数量" hint="0~8；减少时手上有单的先跑完">
        <Space>
          <InputNumber
            min={0}
            max={8}
            disabled={!isControl}
            value={c.sim_rider_count}
            onChange={(v) => v != null && store.send("set_config", { sim_rider_count: v })}
          />
          <Button
            disabled={!isControl || c.sim_rider_count >= 8}
            onClick={() =>
              store.send("set_config", { sim_rider_count: Math.min(8, c.sim_rider_count + 1) })
            }
          >
            ＋ 加一个
          </Button>
        </Space>
      </Row>
      <Row
        label="算法每骑手上限"
        hint="同一轮里一个 AI 骑手最多吃几单；1 = 一轮一单"
      >
        <InputNumber
          min={1}
          max={3}
          disabled={!isControl}
          value={c.merge_max_per_rider}
          onChange={(v) => v != null && store.send("set_config", { merge_max_per_rider: v })}
        />
      </Row>
      <Row
        label="单店未完成上限"
        hint="同一家店同时压着几单未完成；0 = 不限。压太多谁也合不成"
      >
        <InputNumber
          min={0}
          max={6}
          disabled={!isControl}
          value={c.merge_merchant_cap}
          onChange={(v) => v != null && store.send("set_config", { merge_merchant_cap: v })}
        />
      </Row>
      <Row
        label="凑单窗口"
        hint="在店等餐的骑手愿为同店新单多等几分钟；0 = 不等，直接按原计划走"
      >
        <InputNumber
          min={0}
          max={10}
          disabled={!isControl}
          value={c.merge_wait_min}
          onChange={(v) => v != null && store.send("set_config", { merge_wait_min: v })}
        />
      </Row>
      <SwitchRow
        label="AI 批量调度"
        hint="算法统一给 AI 骑手派单；关掉后 AI 只抢单"
        value={c.ai_batch_enabled}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { ai_batch_enabled: v })}
      />

      {/* 名单跟「AI 骑手数量」是一套东西（一批 AI 骑手 + 各自的名字），
          所以紧挨着派单算法，而不是单独占一个大类。 */}
      <SubGroup title="骑手名单" />
      <RiderRosterSection disabled={!isControl} onToast={message.info} />

      {/* 事故率：档位基准率（0.5% / 4% / 22%）是文档定死的，倍率只管手感。
          默认 1.0 = 设计值，嫌吵就往左拉。 */}
      <SubGroup title="事故" />
      <SwitchRow
        label="骑手会出事故"
        hint="关掉就完全不掷事故（演示 / 排查用）"
        value={c.accident_enabled}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { accident_enabled: v })}
      />
      <Row
        label="事故率倍率"
        hint="1.0 = 设计值（合规 0.5% / 超速 4% / 解除限速 22%）；往左更安全"
      >
        <Slider
          style={{ width: 160 }}
          min={0}
          max={300}
          step={10}
          value={Math.round(c.accident_rate_multiplier * 100)}
          disabled={!isControl || !c.accident_enabled}
          onChangeComplete={(v) => store.send("set_config", { accident_rate_multiplier: v / 100 })}
        />
        <Typography.Text type="secondary">×{c.accident_rate_multiplier.toFixed(1)}</Typography.Text>
      </Row>

      {/* 情绪：低到 lazy_below 之下才开始懒——挑单（门槛上浮）+ 磨洋工（速度打折）。 */}
      <SubGroup title="情绪" />
      <SwitchRow
        label="骑手有情绪"
        hint="罚款、超时、在线久了都掉；收工和日结回血。情绪低就变懒"
        value={c.mood_enabled}
        disabled={!isControl}
        onChange={(v) => store.send("set_config", { mood_enabled: v })}
      />
      <Row label="懒惰强度" hint="情绪见底时，接单时薪门槛最多上浮几倍（1.0 = 不影响接单）">
        <Slider
          style={{ width: 160 }}
          min={100}
          max={200}
          step={5}
          value={Math.round(c.mood_lazy_threshold_max * 100)}
          disabled={!isControl || !c.mood_enabled}
          onChangeComplete={(v) => store.send("set_config", { mood_lazy_threshold_max: v / 100 })}
        />
        <Typography.Text type="secondary">×{c.mood_lazy_threshold_max.toFixed(2)}</Typography.Text>
      </Row>
    </div>
  );
}

/**
 * 骑手名单：一行一个名字，按骑手 id 顺序覆盖 AI 骑手。
 *
 * 名单只改名字，不改人数、不改排序规则——它属于「本地算法」那一页，
 * 因为名字是给这批 AI 骑手用的，与谁来做决策（算法还是大模型）无关。
 */
function RiderRosterSection({
  disabled,
  onToast,
}: {
  disabled: boolean;
  onToast: (text: string) => void;
}) {
  const snap = useStore((s) => s.snap);
  const [names, setNames] = useState("");
  const namesDirty = useRef(false);

  // 名单：从快照同步，用户改过就不再覆盖。
  useEffect(() => {
    if (!snap || namesDirty.current) return;
    setNames(
      snap.riders
        .filter((r) => r.kind !== "human")
        .sort((a, b) => a.id - b.id)
        .map((r) => r.name)
        .join("\n"),
    );
  }, [snap]);

  const saveNames = () => {
    const list = names
      .split("\n")
      .map((s) => s.trim())
      .filter(Boolean);
    if (list.length === 0) {
      onToast("名单是空的：至少写一个名字");
      return;
    }
    store.send("set_rider_names", { names: list });
    namesDirty.current = false;
  };

  return (
    <Row label="AI 骑手名字" hint="一行一个，按骑手 id 顺序覆盖；空行跳过，重启后仍在" stack>
      <Input.TextArea
        rows={4}
        disabled={disabled}
        placeholder={"张三\n李四\n王五"}
        value={names}
        onChange={(e) => {
          namesDirty.current = true;
          setNames(e.target.value);
        }}
      />
      <Button disabled={disabled} onClick={saveNames} style={{ marginTop: 8 }}>
        应用名单
      </Button>
    </Row>
  );
}
