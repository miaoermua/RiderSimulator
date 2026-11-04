import {
  Alert,
  App as AntApp,
  Badge,
  Button,
  Empty,
  InputNumber,
  Segmented,
  Select,
  Typography,
} from "antd";
import { PoweroffOutlined } from "@ant-design/icons";
import { COORD_LABEL, SPEEDS, WEATHERS } from "../const";
import { useIsControl, useStore } from "../hooks";
import { PanelHeading } from "./PanelHeading";
import { Row, SubGroup, SwitchRow } from "./SettingsRows";
import type { CoordSystem } from "../protocol";
import { hhmm, nowMinuteOfDay, store, tzOffsetMin } from "../store";

/**
 * 基础设置：运行、世界、服务器。
 *
 * 只管**世界怎么转**——时钟与倍率、天气、种子、坐标显示、停机。
 * 三条边界的划分：
 *
 * - **平台怎么订规矩**（计价 / 派单范围 / 限速 / 抽成）→ 独立的「平台设置」页；
 * - **AI 怎么想**（本地算法 / 大模型）→ 独立的「AI 决策」页；
 * - 剩下这些"环境开关"才是本页。
 *
 * 「运行」这一块是顶栏那组读数的**完整形态**：顶栏为了不挤，只留"当前跑多快"和
 * 一颗状态点；在这里能一次看全钟面、时区、时钟模式与倍率，不用点下拉去猜当前档位。
 */
export function BasicSettingsPanel() {
  const snap = useStore((s) => s.snap);
  const info = useStore((s) => s.info);
  const conn = useStore((s) => s.conn);
  const isControl = useIsControl();
  const { modal } = AntApp.useApp();

  if (!snap) return <Empty style={{ marginTop: 48 }} description="等待快照…" />;
  const c = snap.config;

  const paused = c.paused ?? false;
  const realtime = c.realtime;
  const speed = c.speed_multiplier;

  /** 本机时区，例如 UTC+8。时钟模式那一行要把"跟着谁的表走"说清楚。 */
  const tz = tzOffsetMin();
  const tzLabel = `UTC${tz >= 0 ? "+" : "-"}${Math.floor(Math.abs(tz) / 60)}${
    Math.abs(tz) % 60 ? `:${String(Math.abs(tz) % 60).padStart(2, "0")}` : ""
  }`;

  /**
   * 时钟模式是**互斥的二选一**：实时档跟本机墙钟走，模拟档由倍率推进。
   *
   * 这不是把顶栏那个"实时 / 1x / 2x…"的合并菜单换个样子——合并菜单里
   * 「实时」只是七个选项之一，看不出它和倍率根本不是一类东西；
   * 分开之后，"实时档下倍率不生效"这句话才有地方说。
   */
  const pickRealtime = () => {
    if (paused) store.send("set_paused", { paused: false });
    store.send("set_realtime", {
      enabled: true,
      wall_minute: nowMinuteOfDay(),
      tz_offset_min: tz,
    });
  };
  const pickSimClock = () => {
    store.send("set_realtime", { enabled: false });
  };
  /** 选倍率本身就意味着用模拟时钟，所以服务端会顺带退出实时档。 */
  const pickSpeed = (v: number) => {
    if (paused) store.send("set_paused", { paused: false });
    store.send("set_speed_multiplier", { multiplier: v });
  };

  /** 一个状态点说完全部：连不上 > 暂停 > 跑着（与顶栏同一口径）。 */
  const state: { status: "success" | "processing" | "warning" | "error"; text: string } =
    conn !== "online"
      ? {
          status: conn === "connecting" ? "processing" : "error",
          text: conn === "connecting" ? "连接中" : "未连接",
        }
      : paused
        ? { status: "warning", text: "已暂停" }
        : { status: "success", text: "运行中" };

  const wxFactor = snap.weather_speed_factor ?? 1;

  const stopServer = () =>
    modal.confirm({
      title: "停止服务器？",
      content:
        "服务端会先落库再退出（与 Ctrl-C 同一条收尾路径），控制台随即断线。重启需要回到终端重新运行。",
      okText: "停止服务",
      okButtonProps: { danger: true },
      onOk: () => store.send("stop_server"),
    });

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

      <PanelHeading>运行</PanelHeading>
      <Row
        label="当前时间"
        hint={
          realtime
            ? `实时档：与本机时钟同步（${tzLabel}），订单算法用的是同一个时间`
            : "模拟档：由倍率推进，不需要与本机时钟一致"
        }
      >
        <Typography.Text strong style={{ fontVariantNumeric: "tabular-nums" }}>
          第 {snap.day} 天 {hhmm(snap.sim_minute)}
        </Typography.Text>
      </Row>
      <Row label="运行状态">
        <Badge status={state.status} text={state.text} />
      </Row>
      <Row
        label="时钟模式"
        hint={
          realtime
            ? "实时：钟面 = 本机时间，高峰与出餐按真实时段判定"
            : "模拟：从当前时刻起按倍率自行推进"
        }
      >
        <Segmented
          disabled={!isControl}
          value={realtime ? "realtime" : "sim"}
          options={[
            { label: "实时时间", value: "realtime" },
            { label: "模拟时间", value: "sim" },
          ]}
          onChange={(v) => (v === "realtime" ? pickRealtime() : pickSimClock())}
        />
      </Row>
      <Row
        label="倍率"
        hint={realtime ? "实时档下倍率不生效，切到「模拟时间」才能调" : "每档 1 秒 = N 模拟分钟"}
      >
        <Segmented
          disabled={!isControl || realtime}
          value={String(speed)}
          options={SPEEDS.map((v) => ({ label: `${v}x`, value: String(v) }))}
          onChange={(v) => pickSpeed(Number(v))}
        />
      </Row>
      <Row
        label="天气"
        hint={
          Math.abs(wxFactor - 1) >= 0.005
            ? `当前对骑行速度的影响 ×${wxFactor.toFixed(2)}`
            : "接近 1 表示没影响，不显示系数"
        }
      >
        <Select
          style={{ width: 120 }}
          disabled={!isControl}
          value={snap.weather}
          options={WEATHERS.map(([v, n]) => ({ value: v, label: n }))}
          onChange={(v) => store.send("set_weather", { weather: v })}
        />
      </Row>
      <SwitchRow
        label="暂停"
        hint="暂停时世界不推进；恢复时回到暂停前的倍率"
        value={paused}
        disabled={!isControl}
        onChange={(v) => store.send("set_paused", { paused: v })}
      />

      <PanelHeading>世界</PanelHeading>
      <Row label="每日单量上限" hint="0 = 不限">
        <InputNumber
          min={0}
          disabled={!isControl}
          value={c.max_orders_per_day}
          onChange={(v) => store.send("set_config", { max_orders_per_day: Math.max(0, v ?? 0) })}
        />
      </Row>
      <Row label="世界种子">
        <Typography.Text type="secondary">{c.seed}</Typography.Text>
      </Row>
      <SubGroup title="显示" />
      <Row label="地图坐标系" hint="切换后底图跟着换：GCJ-02 用高德，WGS-84 用 OpenStreetMap">
        <Segmented
          disabled={!isControl}
          value={c.coord_system ?? "gcj02"}
          options={[
            { label: "GCJ-02", value: "gcj02" },
            { label: "WGS-84", value: "wgs84" },
          ]}
          onChange={(v) => store.send("set_config", { coord_system: v as CoordSystem })}
        />
      </Row>
      <Row label="坐标系说明">
        <Typography.Text type="secondary">{COORD_LABEL[c.coord_system ?? "gcj02"]}</Typography.Text>
      </Row>

      <PanelHeading>服务器</PanelHeading>
      <Row
        label="停止服务器"
        hint="先落库再退出，与 Ctrl-C 同一条收尾路径；重启需要回到终端重新运行"
      >
        <Button danger icon={<PoweroffOutlined />} disabled={!isControl} onClick={stopServer}>
          停止服务器
        </Button>
      </Row>
      {info?.hub && (
        <Row label="连接统计" hint="hub 的原始计数，排查「黑屏但没断线」时用" stack>
          <Typography.Text type="secondary" style={{ wordBreak: "break-all" }}>
            {JSON.stringify(info.hub)}
          </Typography.Text>
        </Row>
      )}
    </div>
  );
}
