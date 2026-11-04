import { useEffect, useRef, useState } from "react";
import {
  Alert,
  App as AntApp,
  AutoComplete,
  Button,
  Empty,
  Input,
  Select,
  Space,
  Switch,
} from "antd";
import { useIsControl, useStore } from "../hooks";
import { Row, SubGroup } from "./SettingsRows";
import { store } from "../store";

/** 三层模型的可配字段：机器名 → 中文名。 */
const LAYER_MODEL_FIELDS: Array<[string, string]> = [
  ["rider", "骑手"],
  ["station", "站长"],
  ["director", "烽火台"],
];

/**
 * AI 决策：**交给大模型**的那一半。
 *
 * 这里是「配了 Key 并且打开了战术大脑才会发生」的一切：模型接哪个端点、
 * 用哪个模型、各层要不要分开、今天还能调几次。
 *
 * 与「算法决策」是**降级关系**，不是二选一：没配 Key、或这个开关关着时，
 * AI 骑手照样按算法决策那一页的规则跑；打开只是把判断交给 LLM。
 * 所以这一页的开关关掉不会让世界停摆，只是回到本地算法。
 *
 * 拆分理由：「算法决策」永远生效、没有配额、改完立刻算数；
 * 「AI 决策」要花钱、要联网、可能失败。把两种性质的设置摆在同一页，
 * 读者会以为它们互斥。现在各自一页，菜单上就能看出来。
 */
export function AiSettingsPanel() {
  const snap = useStore((s) => s.snap);
  const info = useStore((s) => s.info);
  const isControl = useIsControl();
  const { modal } = AntApp.useApp();

  if (!snap) return <Empty style={{ marginTop: 48 }} description="等待快照…" />;
  const c = snap.config;

  const llmEnabled = info?.llm_enabled ?? c.llm_brain_enabled;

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

      <SubGroup title="战术大脑" />
      <Row
        label="LLM 战术大脑"
        hint={
          info
            ? `今日调用 ${info.brain_calls_today ?? 0}/${info.brain_max_calls_per_day ?? "-"}${
                info.brain_note ? ` · ${info.brain_note}` : ""
              }`
            : "无 Key 时自动退回算法决策"
        }
      >
        <Switch
          checked={llmEnabled}
          disabled={!isControl}
          onChange={(v) => store.send("set_llm_enabled", { enabled: v })}
        />
      </Row>

      <SubGroup title="接入配置" />
      <LlmSection disabled={!isControl} onConfirm={modal.confirm} />
    </div>
  );
}

/**
 * 模型选择框。
 *
 * 为什么不直接用 antd `AutoComplete`：它**没有下拉箭头**，候选要点进输入框才弹出来，
 * 于是「共 27 个可选模型」这句话对用户等于没说——看不出这里能选。
 * 为什么不直接用 `Select`：`Select` 一旦有 `options` 就**不能自由输入**，
 * 而上游可能不给 `/models` 接口（404、鉴权、企业网关屏蔽），那时用户连模型名都填不进去。
 *
 * 所以两者取长补短：**候选够用时给一个带箭头的 `Select`**，
 * **候选为空（或用户想填清单外的名字）时退回 `AutoComplete`**。
 * 两种形态都保留「能打字」，这是这个控件的底线。
 */
function ModelPicker({
  value,
  options,
  onChange,
  disabled,
  error,
  allowClear,
}: {
  value: string;
  options: Array<{ value: string; label: string }>;
  onChange: (v: string) => void;
  disabled?: boolean;
  /** 上游拉取失败的原因；`null` = 没失败。类型对齐 store 的 `ModelListState`。 */
  error?: string | null;
  allowClear?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const errText = error || null;

  if (options.length === 0) {
    // 没有候选：保留输入框，但**自动展开空面板**并说清原因，
    // 用户就不会在这里反复点、怀疑控件坏了。
    return (
      <AutoComplete
        style={{ width: "100%" }}
        disabled={disabled}
        allowClear={allowClear}
        value={value}
        options={[]}
        open={open}
        onOpenChange={setOpen}
        onChange={onChange}
        placeholder="模型名"
        notFoundContent={errText ? `上游拉取失败：${errText}` : "上游没给模型清单，可直接手填"}
      >
        <Input
          value={value}
          onChange={(e) => onChange(e.target.value)}
          placeholder="模型名，如 deepseek-chat"
          suffix={
            <span
              aria-hidden
              style={{ color: "rgba(0,0,0,0.25)", cursor: "pointer" }}
              onClick={() => setOpen((v) => !v)}
            >
              ▾
            </span>
          }
        />
      </AutoComplete>
    );
  }

  return (
    <Select
      showSearch
      allowClear={allowClear}
      disabled={disabled}
      open={open}
      onOpenChange={setOpen}
      placeholder="点箭头选，或直接输入"
      value={value || undefined}
      options={options}
      // showSearch 自己会过滤；这里再过一遍会把它筛空。
      filterOption={() => true}
      onChange={(v) => onChange(v ?? "")}
      // 允许填清单外的模型名（上游刚上新、或清单被截断）。
      onSearch={(s) => {
        if (s && !options.some((o) => o.value === s)) onChange(s);
      }}
      style={{ width: "100%" }}
    />
  );
}

/**
 * LLM 接入：Key / Base URL / 模型 / 分层模型。
 *
 * 输入框持有草稿，快照刷新时只在「未被编辑过」的情况下回填，
 * 保证每秒一次的快照不会打断输入。
 */
function LlmSection({
  disabled,
  onConfirm,
}: {
  disabled: boolean;
  onConfirm: (cfg: { title: string; content: string; onOk: () => void }) => void;
}) {
  const info = useStore((s) => s.info);
  const models = useStore((s) => s.models);
  const [key, setKey] = useState("");
  const [base, setBase] = useState("");
  const [model, setModel] = useState("");
  const [layerModels, setLayerModels] = useState<Record<string, string>>({});
  const baseTouched = useRef(false);
  const modelTouched = useRef(false);
  const layerTouched = useRef(false);

  useEffect(() => {
    if (baseTouched.current) return;
    setBase(info?.llm_base_url ?? "");
  }, [info]);

  useEffect(() => {
    if (modelTouched.current) return;
    setModel(info?.llm_model ?? "");
  }, [info]);

  // 进面板就拉一次上游模型清单——下拉框有值才不至于手打模型名打错。
  // 观战身份调不了（服务端只认控制端），所以只在有权限时问。
  useEffect(() => {
    if (!disabled) store.listModels();
  }, [disabled]);

  // 分层模型：从最近一次模型清单回填，用户改过就不再覆盖。
  useEffect(() => {
    if (layerTouched.current || !models) return;
    setLayerModels(models.current ?? {});
  }, [models]);

  /** 上游给的模型名做成下拉候选；输入框仍允许自由填（上游可能不给 models 接口）。 */
  const modelOptions: Array<{ value: string; label: string }> = (models?.models ?? [])
    // 上游偶尔给出空 id 或非字符串（见过 `{id: null}` 的脏数据）。
    // 过滤掉而不是让它们进 options，否则 Select 会拿 undefined 当 value。
    .filter((m): m is typeof m & { id: string } => typeof m?.id === "string" && m.id !== "")
    .map((m) => ({ value: m.id, label: m.id }));

  const saveLlm = () => {
    const body: Record<string, unknown> = { base_url: base.trim(), model: model.trim() };
    if (key.trim()) body.api_key = key.trim(); // 留空 = 不碰已存的 Key
    // 分层模型：只发这三个已知层；空串 = 该层回退到全局模型。
    body.layer_models = Object.fromEntries(
      LAYER_MODEL_FIELDS.map(([k]) => [k, (layerModels[k] ?? "").trim()]),
    );
    store.send("set_llm_config", body);
    setKey("");
  };

  return (
    <>
      <Row
        label="API Key"
        hint={info?.llm_configured ? `已配置（${info.llm_model || "?"}）` : "未配置：填一个 Key 才能用 LLM 大脑"}
        stack
      >
        <Input.Password
          disabled={disabled}
          autoComplete="new-password"
          placeholder="sk-…（留空 = 不改）"
          value={key}
          onChange={(e) => setKey(e.target.value)}
        />
      </Row>
      <Row label="Base URL" hint="OpenAI 兼容端点的根，一般到 /v1 为止；留空 = 用默认" stack>
        <Input
          disabled={disabled}
          placeholder="https://api.openai.com/v1"
          value={base}
          onChange={(e) => {
            baseTouched.current = true;
            setBase(e.target.value);
          }}
        />
      </Row>
      <Row label="模型" hint="三层没有单独指定时都用它；点右侧箭头看候选" stack>
        <ModelPicker
          disabled={disabled}
          value={model}
          options={modelOptions}
          error={models?.error}
          onChange={(v) => {
            modelTouched.current = true;
            setModel(v);
          }}
        />
      </Row>

      <Row
        label="上游模型列表"
        hint={
          models?.loading
            ? "拉取中…"
            : models?.error
              ? `拉取失败：${models.error}`
              : models
                ? `共 ${models.models.length} 个模型，可在上方「模型」与各层模型里点箭头选择`
                : "进面板时自动拉取"
        }
      >
        <Button disabled={disabled} loading={models?.loading} onClick={() => store.listModels()}>
          刷新
        </Button>
      </Row>

      {LAYER_MODEL_FIELDS.map(([field, label]) => (
        <Row
          key={field}
          label={`${label}层模型`}
          hint={`留空 = 用全局模型${modelOptions.length ? "；点箭头看候选" : ""}`}
          stack
        >
          <ModelPicker
            disabled={disabled}
            allowClear
            value={layerModels[field] ?? ""}
            options={modelOptions}
            error={models?.error}
            onChange={(v) => {
              layerTouched.current = true;
              setLayerModels((d) => ({ ...d, [field]: v }));
            }}
          />
        </Row>
      ))}

      <Space style={{ marginTop: 8 }}>
        <Button disabled={disabled} onClick={saveLlm}>
          保存
        </Button>
        <Button
          danger
          disabled={disabled}
          onClick={() =>
            onConfirm({
              title: "清空 API Key？",
              content: "清空后 LLM 战术大脑会自动关闭。",
              onOk: () => store.send("set_llm_config", { api_key: "" }),
            })
          }
        >
          清除 Key
        </Button>
      </Space>
    </>
  );
}
