import type { ReactNode } from "react";
import { Switch, theme, Typography } from "antd";

/**
 * 设置页的公共骨架：三级标题 + 两种行。
 *
 * 面板从「运行设置」一个拆成「基础设置」和「AI 决策」两个之后，行与标题的实现
 * 只能有一份——各写一份的结局是两边字号、间距慢慢错开（`PanelHeading` 当初
 * 就是为这件事从两个面板里提出来的）。
 *
 * 层级从上到下：
 *
 * - `PanelHeading`（`./PanelHeading.tsx`，16px/600）：面板内的大类，如「计价」；
 * - `GroupHeading`（15px/600 + 主色竖条）：大类里的**组**，如「本地算法」；
 * - `SubGroup`（13px/600 次级色）：组里的小节，如「派单算法」「事故」。
 *
 * 三级都留着是有意的：「AI 决策」面板要同时表达「本地算法 / AI 设置」这两组，
 * 以及各组下面的「派单算法 / 骑手名单 / 事故 / 情绪」。砍掉任一级，
 * 「事故到底属于谁」这类疑问就会回来——那正是过去把 `SubGroup` 加进来的原因。
 */

/**
 * 组标题，位于 `PanelHeading` 与 `SubGroup` 之间。
 *
 * 靠两样东西表达"比大类低、比小节高"：一条主色竖条（与大类标题的纯文字区分），
 * 以及一条贴顶的细分隔线（把上一组彻底收尾）。`first` 用于面板第一组——
 * 它头顶没有内容，再画分隔线就成了悬空的一道杠。
 */
export function GroupHeading({
  children,
  first,
}: {
  children: ReactNode;
  first?: boolean;
}) {
  const { token } = theme.useToken();
  return (
    <div
      style={{
        display: "flex",
        alignItems: "center",
        gap: 8,
        marginTop: first ? 0 : 32,
        paddingTop: first ? 0 : 16,
        borderTop: first ? undefined : `1px solid ${token.colorBorderSecondary}`,
        fontSize: 15,
        fontWeight: 600,
        color: token.colorText,
      }}
    >
      <span
        aria-hidden
        style={{ width: 3, height: 14, borderRadius: 2, background: token.colorPrimary }}
      />
      {children}
    </div>
  );
}

/** 组内小节标题。比大类标题小一档，位置上贴着它下面的第一条设置行。 */
export function SubGroup({ title }: { title: string }) {
  const { token } = theme.useToken();
  return (
    <div
      style={{
        marginTop: 16,
        marginBottom: 2,
        fontSize: 13,
        fontWeight: 600,
        color: token.colorTextTertiary,
      }}
    >
      {title}
    </div>
  );
}

/** 一行设置：左标签 + 说明，右控件。`stack` 让控件另起一行占满宽度（长输入框 / 大段文案）。 */
export function Row({
  label,
  hint,
  stack,
  children,
}: {
  label: string;
  hint?: string;
  stack?: boolean;
  children: React.ReactNode;
}) {
  return (
    <div className={`set-row${stack ? " stack" : ""}`}>
      <div>
        <div>{label}</div>
        {hint && <Typography.Text type="secondary">{hint}</Typography.Text>}
      </div>
      <div className="set-ctl">{children}</div>
    </div>
  );
}

/** 开关型设置行。开关的 4 个参数每次都一样，单独包一层省得每处都写。 */
export function SwitchRow({
  label,
  hint,
  value,
  disabled,
  onChange,
}: {
  label: string;
  hint?: string;
  value: boolean;
  disabled: boolean;
  onChange: (v: boolean) => void;
}) {
  return (
    <Row label={label} hint={hint}>
      <Switch checked={value} disabled={disabled} onChange={onChange} />
    </Row>
  );
}
