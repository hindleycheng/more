import { useEffect, useMemo, useState } from "react";
import {
  Alert,
  Button,
  Card,
  Col,
  Divider,
  Form,
  Input,
  InputNumber,
  message,
  Modal,
  Row,
  Select,
  Space,
  Switch,
  Tag,
  Tooltip,
  Typography,
} from "antd";
import { CopyOutlined, DeleteOutlined, PlusOutlined, ReloadOutlined } from "@ant-design/icons";
import { api, errText } from "../api";
import { useStore } from "../store";
import type { ModelInfo, ProxySettings as PS } from "../types";

const { Paragraph, Text } = Typography;

function genApiKey(): string {
  const arr = new Uint8Array(16);
  crypto.getRandomValues(arr);
  const hex = Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
  return `SK-${hex}`;
}

const copyText = (s: string, tip: string) => {
  navigator.clipboard.writeText(s);
  message.success(tip);
};

export default function Proxy() {
  const settings = useStore((s) => s.settings);
  const proxy = useStore((s) => s.proxy);
  const saveSettings = useStore((s) => s.saveSettings);
  const reloadProxy = useStore((s) => s.reloadProxy);

  const [form] = Form.useForm();
  const [saving, setSaving] = useState(false);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [modelsLoading, setModelsLoading] = useState(false);
  const [modelsError, setModelsError] = useState("");

  useEffect(() => {
    const p = settings.proxy;
    form.setFieldsValue({
      ...p,
      modelMapList: Object.entries(p.modelMap || {}).map(([from, to]) => ({ from, to })),
    });
    if (!p.apiKey) form.setFieldValue("apiKey", genApiKey());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [settings.proxy]);

  const loadModels = async (silent = false) => {
    setModelsLoading(true);
    setModelsError("");
    try {
      const list = await api.listModels();
      setModels(list);
      if (list.length === 0) {
        setModelsError("未获取到模型，可能当前账号无权限");
      } else if (!silent) {
        message.success(`已获取 ${list.length} 个 WorkBuddy 模型`);
      }
    } catch (e) {
      setModelsError(errText(e) || "获取模型列表失败");
    } finally {
      setModelsLoading(false);
    }
  };
  useEffect(() => {
    loadModels(true);
    void reloadProxy();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const onModelChange = (id: string) => {
    const m = models.find((x) => x.id === id);
    if (!m) return;
    if (m.contextWindow > 0) form.setFieldValue("contextWindow", m.contextWindow);
    if (m.defaultEffort) form.setFieldValue("reasoningEffort", m.defaultEffort);
  };

  const onSave = async () => {
    try {
      const v = await form.validateFields();
      const { modelMapList, ...rest } = v;
      const modelMap: Record<string, string> = {};
      for (const item of modelMapList || []) {
        if (item?.from?.trim() && item?.to?.trim()) {
          modelMap[item.from.trim()] = item.to.trim();
        }
      }
      const next: PS = { ...settings.proxy, ...rest, modelMap };
      setSaving(true);
      await saveSettings({ ...settings, proxy: next });
      message.success("代理设置已保存");
      await reloadProxy();
    } catch (e) {
      if (errText(e)) message.error(errText(e));
    } finally {
      setSaving(false);
    }
  };

  const enabled = Form.useWatch("enabled", form);
  const apiKey = Form.useWatch("apiKey", form);
  const defaultModel = Form.useWatch("defaultModel", form);
  const strategy = Form.useWatch("strategy", form);

  const modelOptions = useMemo(() => {
    const seen = new Set<string>();
    const opts = models.map((m) => {
      seen.add(m.id);
      return { value: m.id, label: m.name === m.id ? m.id : `${m.name} · ${m.id}` };
    });
    for (const extra of [
      defaultModel,
      form.getFieldValue("routeThinkModel"),
      form.getFieldValue("routeLongContextModel"),
      form.getFieldValue("routeLightModel"),
    ]) {
      if (extra && !seen.has(extra)) {
        seen.add(extra);
        opts.push({ value: extra, label: extra });
      }
    }
    return opts;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [models, defaultModel]);

  const selectedModel = models.find((m) => m.id === defaultModel);
  const baseUrl = proxy?.baseUrl || `http://${settings.proxy.host}:${settings.proxy.port}/v1`;
  const originUrl = baseUrl.replace(/\/v1\/?$/, "");

  const previewAndWrite = async (target: "claude-code" | "opencode", doWrite: boolean) => {
    try {
      const pv = await api.clientConfigPreview(target);
      if (!doWrite) {
        Modal.info({
          title: target === "claude-code" ? "Claude Code 配置预览" : "OpenCode 配置预览",
          width: 680,
          content: (
            <div>
              <Paragraph type="secondary">{pv.note}</Paragraph>
              <Paragraph type="secondary" className="wm-mono">{pv.path}</Paragraph>
              <pre style={{ maxHeight: 360, overflow: "auto", fontSize: 12, background: "rgba(127,127,127,0.1)", padding: 12, borderRadius: 8 }}>
                {pv.content}
              </pre>
              <Button icon={<CopyOutlined />} onClick={() => copyText(pv.content, "已复制配置内容")}>
                复制配置 JSON
              </Button>
            </div>
          ),
        });
        return;
      }
      Modal.confirm({
        title: "确认写入客户端配置文件？",
        width: 640,
        content: (
          <div>
            <p>将把下方合并后的配置写入 <Text code>{pv.path}</Text>。</p>
            <p>原有配置会先自动备份（生成 .more-bak-时间戳 副本），不会覆盖文件里的其它设置。写入内容基于<strong>已保存</strong>的反代设置（若刚改表单请先点保存设置）。</p>
            <pre style={{ maxHeight: 260, overflow: "auto", fontSize: 12, background: "rgba(127,127,127,0.1)", padding: 12, borderRadius: 8 }}>
              {pv.content}
            </pre>
          </div>
        ),
        okText: "确认写入（先备份）",
        cancelText: "取消",
        onOk: async () => {
          const r = await api.clientConfigWrite(target);
          Modal.success({ title: "写入成功", content: `${r.message}${r.backupPath ? `\n备份文件：${r.backupPath}` : ""}` });
        },
      });
    } catch (e) {
      message.error(errText(e));
    }
  };

  return (
    <div className="wm-page">
      <Row gutter={16}>
        <Col xs={24} lg={14}>
          <Card title="本地反向代理" size="small">
            <Form form={form} layout="vertical" initialValues={settings.proxy}>
              <Space size="large" wrap>
                <Form.Item name="enabled" label="启用反代" valuePropName="checked">
                  <Switch />
                </Form.Item>
                <Form.Item name="host" label="监听地址">
                  <Input style={{ width: 140 }} />
                </Form.Item>
                <Form.Item name="port" label="端口">
                  <InputNumber style={{ width: 100 }} min={1} max={65535} />
                </Form.Item>
                <Form.Item name="clientVersion" label="协议头版本" tooltip="出站请求头对齐的 WorkBuddy 官方桌面版本号，默认 5.12.3">
                  <Input style={{ width: 110 }} placeholder="5.12.3" />
                </Form.Item>
              </Space>

              {!enabled && (
                <Alert type="warning" showIcon style={{ marginBottom: 16 }} message="反代未启用，保存后不会启动 HTTP 服务。" />
              )}
              {(!apiKey || apiKey === "") && (
                <Alert type="error" showIcon style={{ marginBottom: 16 }} message="API Key 为空：任何本地进程都能调用你的账号积分，建议设置密钥。" />
              )}
              {enabled && proxy?.blocker && (
                <Alert type="error" showIcon style={{ marginBottom: 16 }} message="反代没能启动" description={proxy.blocker} />
              )}

              <Form.Item label="主访问密钥 (Bearer Key / x-api-key)" tooltip="拥有完整号池权限；支持 OpenAI Bearer 与 Anthropic x-api-key 两种请求头">
                <Space.Compact style={{ width: "100%" }}>
                  <Form.Item name="apiKey" noStyle>
                    <Input.Password className="wm-mono" placeholder="自动生成 SK-… 随机密钥" visibilityToggle />
                  </Form.Item>
                  <Tooltip title="随机生成新密钥">
                    <Button icon={<ReloadOutlined />} onClick={() => {
                      form.setFieldValue("apiKey", genApiKey());
                      message.success("已生成新密钥，记得保存");
                    }} />
                  </Tooltip>
                  <Tooltip title="复制密钥">
                    <Button icon={<CopyOutlined />} onClick={() => copyText(apiKey || "", "已复制 API Key")} />
                  </Tooltip>
                </Space.Compact>
              </Form.Item>

              <Divider orientation="left" plain>调度、限流与账号池</Divider>
              <Row gutter={12}>
                <Col span={12}>
                  <Form.Item name="strategy" label="调度策略">
                    <Select
                      options={[
                        { value: "expire-first", label: "到期优先（快过期先用）" },
                        { value: "smart", label: "智能（余额优先）" },
                        { value: "round-robin", label: "轮询" },
                        { value: "drain", label: "集中消耗（低余额优先）" },
                      ]}
                    />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item label="默认模型" tooltip="实时拉取 WorkBuddy 内置模型">
                    <Space.Compact style={{ width: "100%" }}>
                      <Form.Item name="defaultModel" noStyle>
                        <Select
                          showSearch
                          style={{ width: "100%" }}
                          placeholder="选择模型"
                          optionFilterProp="label"
                          loading={modelsLoading}
                          options={modelOptions}
                          onChange={onModelChange}
                          notFoundContent={modelsLoading ? "加载中…" : modelsError || "点右侧刷新获取模型"}
                        />
                      </Form.Item>
                      <Tooltip title="刷新模型列表">
                        <Button icon={<ReloadOutlined />} loading={modelsLoading} onClick={() => loadModels()} />
                      </Tooltip>
                    </Space.Compact>
                  </Form.Item>
                  {modelsError && <div style={{ color: "#ff4d4f", fontSize: 12, marginTop: -18, marginBottom: 12 }}>{modelsError}</div>}
                </Col>
                <Col span={12}>
                  <Form.Item name="contextWindow" label="上下文窗口(tokens)">
                    <InputNumber style={{ width: "100%" }} min={1000} step={1000} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="reasoningEffort" label="默认思考强度">
                    <Select
                      options={[
                        { value: "none", label: "关闭" },
                        { value: "low", label: "低" },
                        { value: "medium", label: "中" },
                        { value: "high", label: "高" },
                      ]}
                    />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="stickyTtlMin" label="会话粘性窗口(分钟)">
                    <InputNumber style={{ width: "100%" }} min={0} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="maxRetries" label="Failover 最大换号数">
                    <InputNumber style={{ width: "100%" }} min={1} max={10} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item
                    name="maxConcurrencyPerAccount"
                    label="单账号最大并发（0=不限）"
                    tooltip="限制同一账号同时在跑的请求数，防止多 Agent 并发瞬间触发官方风控。超出并发的请求自动改用号池其它账号或排队等待。"
                  >
                    <InputNumber style={{ width: "100%" }} min={0} max={32} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="rateLimitBaseSec" label="429 首次冷却（秒）" tooltip="模型级 429 限流的基础冷却时间；连续触发按 2 倍递增退避，成功请求后清零">
                    <InputNumber style={{ width: "100%" }} min={10} max={3600} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="rateLimitMaxBackoffMin" label="429 退避封顶（分钟）" tooltip="指数退避最长不超过该时长（上游带 Retry-After 时优先按上游要求）">
                    <InputNumber style={{ width: "100%" }} min={1} max={240} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item
                    name="excludeDesktopAccounts"
                    label="避让桌面端专用账号"
                    valuePropName="checked"
                    tooltip="开启后，poolTag 为「桌面端专用」的账号不会被反代选用，避免和你本机官方客户端抢额度"
                  >
                    <Switch />
                  </Form.Item>
                </Col>
                {strategy === "expire-first" && (
                  <Col span={12}>
                    <Form.Item name="expiringWindowDays" label="临期窗口（天）" tooltip="多少天内到期的积分算「即将到期」，默认 7 天">
                      <InputNumber style={{ width: "100%" }} min={1} max={365} step={1} />
                    </Form.Item>
                  </Col>
                )}
              </Row>
              {strategy === "expire-first" && (
                <Alert
                  type="info"
                  showIcon
                  style={{ marginBottom: 16 }}
                  message="到期优先如何选号"
                  description="先用最近到期且有余额的账号；同一到期日保留会话粘性。429 按「账号+模型」独立退避冷却，不再锁死整个账号；积分不足走账号级冷却并在刷新出余额后自动恢复。"
                />
              )}

              <Divider orientation="left" plain>模型映射与场景路由（选填）</Divider>
              <Form.Item label="模型映射表" tooltip="客户端发来的模型名（如 claude-sonnet-4-5）自动改写为号池里的上游模型；优先级低于下方场景路由">
                <Form.List name="modelMapList">
                  {(fields, { add, remove }) => (
                    <Space direction="vertical" style={{ width: "100%" }}>
                      {fields.map((f) => (
                        <Space key={f.key} style={{ width: "100%" }} align="baseline">
                          <Form.Item name={[f.name, "from"]} noStyle>
                            <Input placeholder="客户端模型名，如 claude-sonnet-4-5" style={{ width: 240 }} className="wm-mono" />
                          </Form.Item>
                          <span>→</span>
                          <Form.Item name={[f.name, "to"]} noStyle>
                            <Select showSearch placeholder="上游模型" style={{ width: 240 }} options={modelOptions} optionFilterProp="label" />
                          </Form.Item>
                          <Button type="text" danger icon={<DeleteOutlined />} onClick={() => remove(f.name)} />
                        </Space>
                      ))}
                      <Button type="dashed" size="small" icon={<PlusOutlined />} onClick={() => add({ from: "", to: "" })}>
                        添加映射
                      </Button>
                    </Space>
                  )}
                </Form.List>
              </Form.Item>
              <Row gutter={12}>
                <Col span={12}>
                  <Form.Item name="routeThinkModel" label="思考场景模型（留空不启用）">
                    <Select allowClear showSearch placeholder="不启用" options={modelOptions} optionFilterProp="label" />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="routeLightModel" label="轻量场景模型（留空不启用）">
                    <Select allowClear showSearch placeholder="不启用" options={modelOptions} optionFilterProp="label" />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="routeLongContextModel" label="长上下文场景模型（留空不启用）">
                    <Select allowClear showSearch placeholder="不启用" options={modelOptions} optionFilterProp="label" />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="routeLongContextTokens" label="长上下文阈值（估算 tokens）">
                    <InputNumber style={{ width: "100%" }} min={1000} step={1000} />
                  </Form.Item>
                </Col>
                <Col span={12}>
                  <Form.Item name="routeLightMaxChars" label="轻量阈值（用户文本字符数上限）">
                    <InputNumber style={{ width: "100%" }} min={10} max={100000} />
                  </Form.Item>
                </Col>
              </Row>

              <Divider orientation="left" plain>附加子 Key（选填：给不同工具分配不同账号池 / 每日预算）</Divider>
              <Form.List name="extraApiKeys">
                {(fields, { add, remove }) => (
                  <Space direction="vertical" style={{ width: "100%" }}>
                    {fields.map((f) => (
                      <Card key={f.key} size="small" style={{ marginBottom: 4 }}>
                        <Row gutter={8} align="middle">
                          <Col span={6}>
                            <Form.Item name={[f.name, "label"]} noStyle>
                              <Input placeholder="备注名，如 Codex" />
                            </Form.Item>
                          </Col>
                          <Col span={10}>
                            <Form.Item name={[f.name, "key"]} noStyle rules={[{ min: 16, message: "至少 16 位" }]}>
                              <Input placeholder="子 Key（≥16 位）" className="wm-mono" />
                            </Form.Item>
                          </Col>
                          <Col span={4}>
                            <Form.Item name={[f.name, "enabled"]} valuePropName="checked" noStyle>
                              <Switch size="small" />
                            </Form.Item>
                          </Col>
                          <Col span={4} style={{ textAlign: "right" }}>
                            <Button type="text" danger icon={<DeleteOutlined />} onClick={() => remove(f.name)} />
                          </Col>
                        </Row>
                        <Row gutter={8} style={{ marginTop: 8 }} align="middle">
                          <Col span={14}>
                            <Form.Item name={[f.name, "allowedPoolTags"]} noStyle tooltip="限制此 Key 只能用这些用途标签的账号（空 = 不限）">
                              <Select
                                mode="multiple"
                                allowClear
                                style={{ width: "100%" }}
                                placeholder="可用账号池标签（空 = 全部非桌面端避让池）"
                                options={[
                                  { value: "general", label: "general（通用）" },
                                  { value: "proxy", label: "proxy（反代专用）" },
                                  { value: "desktop", label: "desktop（桌面端专用）" },
                                ]}
                              />
                            </Form.Item>
                          </Col>
                          <Col span={10}>
                            <Form.Item name={[f.name, "dailyCreditLimit"]} noStyle tooltip="每日积分预算上限（本地估算口径，0 表示不限）">
                              <InputNumber style={{ width: "100%" }} min={0} placeholder="每日积分上限（0=不限）" />
                            </Form.Item>
                          </Col>
                        </Row>
                      </Card>
                    ))}
                    <Button
                      type="dashed"
                      size="small"
                      icon={<PlusOutlined />}
                      onClick={() => add({ label: "", key: genApiKey(), enabled: true, allowedPoolTags: ["proxy"], dailyCreditLimit: 0 })}
                    >
                      添加子 Key
                    </Button>
                  </Space>
                )}
              </Form.List>

              <Divider />
              <Button type="primary" loading={saving} onClick={onSave}>保存设置</Button>
            </Form>
          </Card>
        </Col>

        <Col xs={24} lg={10}>
          <Card title="接入信息" size="small" style={{ marginBottom: 16 }}>
            <Space direction="vertical" style={{ width: "100%" }}>
              <Text type="secondary">服务状态</Text>
              <Alert type={proxy?.running ? "success" : "info"} showIcon message={proxy?.running ? "反代运行中" : settings.proxy.enabled ? "已启用但未运行" : "未启用"} />
              <Text type="secondary">OpenAI Base URL</Text>
              <Space.Compact style={{ width: "100%" }}>
                <Input readOnly value={baseUrl} className="wm-mono" />
                <Tooltip title="复制"><Button icon={<CopyOutlined />} onClick={() => copyText(baseUrl, "已复制 Base URL")} /></Tooltip>
              </Space.Compact>
              <Text type="secondary" style={{ marginTop: 8 }}>Anthropic Base URL（Claude Code 用，不带 /v1）</Text>
              <Space.Compact style={{ width: "100%" }}>
                <Input readOnly value={originUrl} className="wm-mono" />
                <Tooltip title="复制"><Button icon={<CopyOutlined />} onClick={() => copyText(originUrl, "已复制 Anthropic Base URL")} /></Tooltip>
              </Space.Compact>
              <Text type="secondary" style={{ marginTop: 8 }}>API Key</Text>
              <Space.Compact style={{ width: "100%" }}>
                <Input.Password readOnly value={apiKey || ""} className="wm-mono" visibilityToggle />
                <Tooltip title="复制密钥"><Button icon={<CopyOutlined />} onClick={() => copyText(apiKey || "", "已复制 API Key")} /></Tooltip>
              </Space.Compact>
              {selectedModel && (
                <Space size={4} wrap style={{ marginTop: 8 }}>
                  {selectedModel.supportsToolCall && <Tag>工具调用</Tag>}
                  {selectedModel.supportsImages && <Tag>图像</Tag>}
                  {selectedModel.supportsReasoning && <Tag>推理</Tag>}
                  {selectedModel.contextWindow > 0 && <Tag color="blue">上下文 {selectedModel.contextWindow.toLocaleString()}</Tag>}
                </Space>
              )}
              <Paragraph style={{ marginTop: 12, marginBottom: 0 }}>
                支持端点：
                <br />
                <Text code className="wm-mono">POST {baseUrl}/chat/completions</Text>
                <br />
                <Text code className="wm-mono">POST {originUrl}/v1/messages（Anthropic）</Text>
                <br />
                <Text code className="wm-mono">GET {baseUrl}/models</Text>
              </Paragraph>
            </Space>
          </Card>

          <Card title="一键接入 Claude Code / OpenCode" size="small" style={{ marginBottom: 16 }}>
            <Space direction="vertical" style={{ width: "100%" }}>
              <Text strong>Claude Code（Anthropic 协议直连）</Text>
              <Space wrap>
                <Button size="small" onClick={() => previewAndWrite("claude-code", false)}>预览 / 复制配置</Button>
                <Button size="small" type="primary" ghost onClick={() => previewAndWrite("claude-code", true)}>写入 settings.json（自动备份）</Button>
              </Space>
              <Divider style={{ margin: "8px 0" }} />
              <Text strong>OpenCode（OpenAI 兼容协议）</Text>
              <Space wrap>
                <Button size="small" onClick={() => previewAndWrite("opencode", false)}>预览 / 复制配置</Button>
                <Button size="small" type="primary" ghost onClick={() => previewAndWrite("opencode", true)}>写入 opencode.json（自动备份）</Button>
              </Space>
            </Space>
          </Card>

          {proxy?.modelCooldowns && proxy.modelCooldowns.length > 0 && (
            <Card title="模型级限流冷却（不影响同账号其它模型）" size="small">
              <Space direction="vertical" size={4} style={{ width: "100%" }}>
                {proxy.modelCooldowns.map((m, i) => (
                  <div key={i} style={{ fontSize: 12 }}>
                    <Tag color={m.isQuota ? "red" : "orange"}>{m.isQuota ? "积分不足" : `${m.strikes} 次 429`}</Tag>
                    {m.nickname || m.uid.slice(0, 6)} · <Text className="wm-mono">{m.model}</Text> · 约剩 {Math.max(1, Math.ceil(m.remainSec / 60))} 分钟
                  </div>
                ))}
                <Button size="small" style={{ marginTop: 6 }} onClick={() => void reloadProxy()}>刷新冷却状态</Button>
              </Space>
            </Card>
          )}
        </Col>
      </Row>
    </div>
  );
}
