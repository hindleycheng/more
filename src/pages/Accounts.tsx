import { useEffect, useMemo, useState } from "react";
import {
  Alert,
  Badge,
  Button,
  Card,
  Col,
  Empty,
  Input,
  message,
  Modal,
  Popconfirm,
  Progress,
  Row,
  Select,
  Space,
  Switch,
  Tag,
  Tooltip,
} from "antd";
import {
  DeleteOutlined,
  EditOutlined,
  ProfileOutlined,
  ReloadOutlined,
  UserAddOutlined,
} from "@ant-design/icons";
import { api, errText } from "../api";
import { useStore } from "../store";
import type { Account, CliStatus, ModelCooldownItem } from "../types";
import CreditLedgerDrawer from "./CreditLedgerDrawer";

const sourceLabel: Record<string, string> = {
  oauth: "网页授权",
  scan: "扫描",
  manual: "手动",
};

function fmtTime(s?: string | null): string {
  if (!s) return "—";
  const d = new Date(s);
  if (isNaN(d.getTime())) return "—";
  return d.toLocaleString("zh-CN", { hour12: false });
}

function fmtNum(n: number): string {
  return Math.round(n).toLocaleString("zh-CN");
}

// 到期时间展示：日期 + 相对天数；无到期视为长期有效。
function fmtExpire(ms?: number | null): { text: string; days: number | null } {
  if (!ms) return { text: "长期有效", days: null };
  const d = new Date(ms);
  if (isNaN(d.getTime())) return { text: "长期有效", days: null };
  const days = Math.ceil((ms - Date.now()) / 86400000);
  const date = d.toLocaleDateString("zh-CN");
  if (days < 0) return { text: `${date}（已过期）`, days };
  return { text: `${date}（剩 ${days} 天）`, days };
}

export default function Accounts() {
  const accounts = useStore((s) => s.accounts);
  const reloadAccounts = useStore((s) => s.reloadAccounts);

  const [refreshing, setRefreshing] = useState(false);

  // 积分清单抽屉
  const [ledgerUid, setLedgerUid] = useState("");
  const [ledgerName, setLedgerName] = useState("");

  // OAuth 弹窗
  const [oauthOpen, setOauthOpen] = useState(false);
  const [oauthSession, setOauthSession] = useState("");
  const [oauthStatus, setOauthStatus] = useState<
    "idle" | "pending" | "authorized" | "expired"
  >("idle");

  // 标签编辑
  const [tagOpen, setTagOpen] = useState(false);
  const [tagUid, setTagUid] = useState("");
  const [tagValue, setTagValue] = useState<string>("");

  const [modelCooldowns, setModelCooldowns] = useState<ModelCooldownItem[]>([]);
  const [cliStatus, setCliStatus] = useState<CliStatus | null>(null);
  const [keepaliveBusy, setKeepaliveBusy] = useState(false);
  const [claimBusy, setClaimBusy] = useState(false);
  const [cliBusy, setCliBusy] = useState(false);
  const [cliSelectedUid, setCliSelectedUid] = useState("");
  const [deskSelectedUid, setDeskSelectedUid] = useState("");

  const reloadAux = async () => {
    try {
      const p = await api.proxyStatus();
      setModelCooldowns(p.modelCooldowns || []);
    } catch { /* ignore */ }
    try {
      setCliStatus(await api.codebuddyCliStatus());
    } catch { /* ignore */ }
  };
  useEffect(() => {
    void reloadAux();
  }, [accounts.length]);

  const runKeepalive = async () => {
    setKeepaliveBusy(true);
    try {
      const rs = await api.runTokenKeepaliveNow();
      const ok = rs.filter((r) => r.ok).length;
      if (rs.length === 0) message.info("没有可保活的账号（均已掉号或无 refresh token）");
      else message.success(`Token 保活完成：${ok}/${rs.length} 成功`);
      await Promise.all([reloadAccounts(), reloadAux()]);
    } catch (e) {
      message.error(errText(e));
    } finally {
      setKeepaliveBusy(false);
    }
  };

  const runClaimRewards = async () => {
    setClaimBusy(true);
    try {
      const rs = await api.claimRewardsNow();
      const total = rs.reduce((s, r) => s + r.claimedCount, 0);
      const lines = rs
        .filter((r) => r.claimedCount > 0 || r.error)
        .map((r) => `${r.nickname}：领取 ${r.claimedCount} 项${r.details.length ? "（" + r.details.join("；") + "）" : ""}${r.error ? "（" + r.error + "）" : ""}`);
      Modal.info({
        title: `奖励检查完成：本次领取 ${total} 项`,
        content: (
          <div style={{ whiteSpace: "pre-line", fontSize: 13 }}>
            {lines.length ? lines.join("\n") : "当前没有已达成但未领取的奖励。More 只领取官方判定已达成的奖励，不会替你伪造任务。"}
          </div>
        ),
      });
      await reloadAccounts();
    } catch (e) {
      message.error(errText(e));
    } finally {
      setClaimBusy(false);
    }
  };

  const doCliSwitch = async (uid: string) => {
    if (!uid) return message.warning("请先选择要切到的账号");
    setCliBusy(true);
    try {
      const r = await api.codebuddyCliSwitch(uid);
      message.success(r.message);
      await reloadAux();
    } catch (e) {
      message.error(errText(e));
    } finally {
      setCliBusy(false);
    }
  };

  const doCliRotate = async () => {
    setCliBusy(true);
    try {
      const r = await api.codebuddyCliRotateNow(true);
      message.success(r.message || r.reason || `已按积分到期紧迫度轮换为「${r.activeNickname || ""}」`);
      await reloadAux();
    } catch (e) {
      message.error(errText(e));
    } finally {
      setCliBusy(false);
    }
  };

  const doDesktopSwitch = (uid: string) => {
    if (!uid) return message.warning("请先选择要切到的账号");
    Modal.confirm({
      title: "切换 WorkBuddy 桌面客户端登录凭证？",
      content: "会先备份本机 workbuddy-desktop.info 原文件，再写入目标账号凭证。应用不会强制结束你正在运行的 WorkBuddy，请在切换完成后手动退出并重启桌面客户端生效。若桌面文件受系统钥匙串加密且本机无法解析密钥，会安全中止并给出提示。",
      okText: "备份并切换",
      cancelText: "取消",
      onOk: async () => {
        try {
          const r = await api.desktopClientSwitch(uid);
          Modal.success({
            title: "桌面端凭证已切换",
            content: `${r.message}${r.backupPath ? `\n\n原文件备份：${r.backupPath}` : ""}`,
          });
          await reloadAux();
        } catch (e) {
          Modal.warning({ title: "桌面端切换未完成", content: errText(e) });
        }
      },
    });
  };

  useEffect(() => {
    let timer: ReturnType<typeof setInterval> | undefined;
    // 只要有待抓取的会话就持续轮询，与弹窗是否显示无关（点「后台等待」也不会中断）。
    if (oauthSession && oauthStatus === "pending") {
      timer = setInterval(async () => {
        try {
          const res = await api.oauthPoll(oauthSession);
          if (res.status === "authorized") {
            setOauthStatus("authorized");
            message.success("登录成功，账号已入库");
            await reloadAccounts();
            // 自动关闭弹窗并复位，登录窗口由后端负责关闭
            setOauthOpen(false);
            setOauthSession("");
            setOauthStatus("idle");
            clearInterval(timer);
          } else if (res.status === "expired") {
            setOauthStatus("expired");
            setOauthSession("");
            clearInterval(timer);
          }
        } catch (e) {
          setOauthStatus("expired");
          setOauthSession("");
          clearInterval(timer);
          message.error(errText(e));
        }
      }, 2000);
    }
    return () => timer && clearInterval(timer);
  }, [oauthSession, oauthStatus, reloadAccounts]);

  const startOAuth = async () => {
    setOauthOpen(true);
    setOauthStatus("pending");
    setOauthSession("");
    try {
      const res = await api.oauthBegin();
      setOauthSession(res.sessionId);
    } catch (e) {
      setOauthStatus("expired");
      message.error(errText(e));
    }
  };

  const refreshAll = async () => {
    setRefreshing(true);
    try {
      const rs = await api.refreshQuota();
      const ok = rs.filter((r) => r.ok).length;
      message.success(`刷新完成：成功 ${ok}/${rs.length}`);
      await reloadAccounts();
    } catch (e) {
      message.error(errText(e));
    } finally {
      setRefreshing(false);
    }
  };

  const refreshOne = async (uid: string) => {
    try {
      const rs = await api.refreshQuota([uid]);
      if (rs[0]?.ok) message.success("积分已刷新");
      else message.warning(rs[0]?.error || "刷新失败");
      await reloadAccounts();
    } catch (e) {
      message.error(errText(e));
    }
  };

  const saveTags = async () => {
    const tags = tagValue
      .split(/[,，\s]+/)
      .map((t) => t.trim())
      .filter(Boolean);
    try {
      await api.setAccountTags(tagUid, tags);
      message.success("标签已更新");
      setTagOpen(false);
      await reloadAccounts();
    } catch (e) {
      message.error(errText(e));
    }
  };

  const totalRemaining = useMemo(
    () => accounts.reduce((s, a) => s + (a.quota?.remaining || 0), 0),
    [accounts],
  );

  return (
    <div className="wm-page">
      <Alert
        type="info"
        showIcon
        style={{ marginBottom: 16 }}
        message="账号通过网页授权添加"
        description="点击「网页授权添加账号」会弹出一个 WorkBuddy 登录窗口，登录后自动抓取凭证入库。授权后即可刷新积分、签到、派猫猫旅行并接入本地反代。"
      />

      <div className="wm-toolbar">
        <Button type="primary" icon={<UserAddOutlined />} onClick={startOAuth}>
          网页授权添加账号
        </Button>
        <Button icon={<ReloadOutlined />} loading={refreshing} onClick={refreshAll}>
          刷新全部积分
        </Button>
        <Tooltip title="主动刷新所有健康账号的 refresh_token，防止长期不用被官方吊销（不消耗积分）">
          <Button loading={keepaliveBusy} onClick={runKeepalive}>Token 立即保活</Button>
        </Tooltip>
        <Tooltip title="只领取官方已判定达成但未领的奖励（completed 任务、可兑换连登档位、已到站旅行），绝不伪造任务上报">
          <Button loading={claimBusy} onClick={runClaimRewards}>领取已达成奖励</Button>
        </Tooltip>
        <span style={{ marginLeft: "auto", opacity: 0.7 }}>
          共 {accounts.length} 个账号 · 剩余积分合计 {Math.round(totalRemaining)}
        </span>
      </div>

      {accounts.length > 0 && (
        <Card title="客户端切号（低风控路线：不经反代，直接切客户端默认账号）" size="small" style={{ marginBottom: 16 }}>
          <Row gutter={[16, 16]}>
            <Col xs={24} lg={13}>
              <Space direction="vertical" size={8} style={{ width: "100%" }}>
                <b>CodeBuddy CLI 后续会话默认账号</b>
                <div style={{ fontSize: 12, opacity: 0.75 }}>
                  当前默认：{cliStatus?.activeNickname || "（未通过 More 设置过）"} · 配置：{cliStatus?.settingsPath}
                </div>
                {cliStatus?.processEnvOverride && (
                  <Alert type="warning" showIcon message="检测到进程环境变量 CODEBUDDY_AUTH_TOKEN，它会覆盖 settings.json；请在系统环境变量中删除后重启本应用和 CLI。" />
                )}
                <Space wrap>
                  <Select
                    style={{ minWidth: 220 }}
                    placeholder="选择要切到的账号"
                    value={cliSelectedUid || undefined}
                    onChange={setCliSelectedUid}
                    options={accounts.map((a) => ({ value: a.uid, label: `${a.nickname}${a.auth_invalid ? "（已掉号）" : ""}` }))}
                  />
                  <Button type="primary" size="small" loading={cliBusy} onClick={() => doCliSwitch(cliSelectedUid)}>设为 CLI 默认账号</Button>
                  <Tooltip title="按积分最近到期紧迫度自动挑选最优账号写入后续会话默认配置">
                    <Button size="small" loading={cliBusy} onClick={doCliRotate}>按到期最优轮换一次</Button>
                  </Tooltip>
                </Space>
                <div style={{ fontSize: 12, opacity: 0.65 }}>
                  只更新之后新开/重载的 CLI 会话，不会强杀或切换正在运行的会话。定时自动轮换可在「窝规」开启。
                </div>
              </Space>
            </Col>
            <Col xs={24} lg={11}>
              <Space direction="vertical" size={8} style={{ width: "100%" }}>
                <b>WorkBuddy 桌面客户端凭证切换</b>
                <div style={{ fontSize: 12, opacity: 0.75 }}>写入桌面端登录文件（先完整备份），重启桌面端生效</div>
                <Space wrap>
                  <Select
                    style={{ minWidth: 200 }}
                    placeholder="选择目标账号"
                    value={deskSelectedUid || undefined}
                    onChange={setDeskSelectedUid}
                    options={accounts.map((a) => ({ value: a.uid, label: a.nickname }))}
                  />
                  <Button size="small" onClick={() => doDesktopSwitch(deskSelectedUid)}>切换桌面端账号</Button>
                </Space>
              </Space>
            </Col>
          </Row>
        </Card>
      )}

      {accounts.length === 0 ? (
        <Empty description="暂无账号，点击「网页授权添加账号」开始" />
      ) : (
        <Row gutter={[16, 16]}>
          {accounts.map((a) => (
            <Col key={a.uid} xs={24} md={12} xl={8}>
              <AccountCard
                a={a}
                onRefresh={() => refreshOne(a.uid)}
                onLedger={() => {
                  setLedgerUid(a.uid);
                  setLedgerName(a.nickname);
                }}
                onToggle={async (v) => {
                  await api.setAccountEnabled(a.uid, v);
                  await reloadAccounts();
                }}
                onDelete={async () => {
                  await api.deleteAccount(a.uid);
                  message.success("已删除");
                  await reloadAccounts();
                }}
                onTags={() => {
                  setTagUid(a.uid);
                  setTagValue(a.tags.join(", "));
                  setTagOpen(true);
                }}
                modelCooldowns={modelCooldowns.filter((m) => m.uid === a.uid)}
                onReauth={startOAuth}
                onPoolTag={async (tag) => {
                  await api.setAccountPoolTag(a.uid, tag);
                  await reloadAccounts();
                }}
                onClearAuthInvalid={async () => {
                  await api.clearAccountAuthInvalid(a.uid);
                  message.success("已清除掉号标记与冷却");
                  await reloadAccounts();
                }}
                onClearCooldown={async () => {
                  await api.clearAccountCooldown(a.uid);
                  message.success("已解除该账号全部冷却");
                  await reloadAux();
                }}
              />
            </Col>
          ))}
        </Row>
      )}

      {/* OAuth 授权弹窗 */}
      <Modal
        open={oauthOpen}
        title="网页授权添加账号"
        onCancel={() => setOauthOpen(false)}
        footer={
          oauthStatus === "authorized" || oauthStatus === "expired"
            ? [
                <Button key="c" type="primary" onClick={() => setOauthOpen(false)}>
                  关闭
                </Button>,
              ]
            : [
                <Button key="c" onClick={() => setOauthOpen(false)}>
                  后台等待
                </Button>,
              ]
        }
      >
        {oauthStatus === "pending" && (
          <Alert
            type="info"
            showIcon
            message="请在弹出的登录窗口中完成登录"
            description="已为你打开 WorkBuddy 登录窗口，请使用微信扫码或手机号登录。登录成功后 More 会自动抓取凭证并入库，无需其他操作。"
          />
        )}
        {oauthStatus === "authorized" && (
          <Alert type="success" showIcon message="登录成功，账号已入库" />
        )}
        {oauthStatus === "expired" && (
          <Alert
            type="error"
            showIcon
            message="未抓取到凭证"
            description="可能你关闭了登录窗口、登录超时，或该页面未把 token 存到可读位置。可重试；若反复失败请反馈。"
          />
        )}
      </Modal>

      {/* 标签编辑 */}
      <Modal
        open={tagOpen}
        title="编辑标签"
        onCancel={() => setTagOpen(false)}
        onOk={saveTags}
      >
        <Input
          value={tagValue}
          onChange={(e) => setTagValue(e.target.value)}
          placeholder="多个标签用逗号分隔，例如：主力,测试"
        />
      </Modal>

      {/* 积分清单抽屉 */}
      <CreditLedgerDrawer
        open={!!ledgerUid}
        onClose={() => setLedgerUid("")}
        uid={ledgerUid}
        nickname={ledgerName}
      />
    </div>
  );
}

function AccountCard({
  a,
  onRefresh,
  onLedger,
  onToggle,
  onDelete,
  onTags,
  modelCooldowns,
  onReauth,
  onPoolTag,
  onClearAuthInvalid,
  onClearCooldown,
}: {
  a: Account;
  onRefresh: () => void;
  onLedger: () => void;
  onToggle: (v: boolean) => void;
  onDelete: () => void;
  onTags: () => void;
  modelCooldowns: ModelCooldownItem[];
  onReauth: () => void;
  onPoolTag: (tag: string) => Promise<void>;
  onClearAuthInvalid: () => Promise<void>;
  onClearCooldown: () => Promise<void>;
}) {
  const q = a.quota;
  const [open, setOpen] = useState(false);
  const nowMs = Date.now();
  const pct = q && q.total > 0 ? Math.round((q.remaining / q.total) * 100) : 0;
  // 卡片概览只列「未过期且还有剩余」的批次（按到期升序）：已过期/已用完的批次不再计入可用。
  const activeResources = (q?.resources || [])
    .filter((r) => r.remaining > 0 && !r.expired && (!r.expire_at || r.expire_at > nowMs))
    .sort((a, b) => (a.expire_at ?? Infinity) - (b.expire_at ?? Infinity));
  const usedUpCount = (q?.resources?.length || 0) - activeResources.length;
  const nearestValidExpire = activeResources.find((r) => r.expire_at)?.expire_at ?? null;
  const exp7Amount = activeResources
    .filter((r) => r.expire_at && r.expire_at - nowMs <= 7 * 86400000)
    .reduce((s, r) => s + r.remaining, 0);
  const uidTail = a.uid.length > 4 ? "…" + a.uid.slice(-4) : a.uid;

  return (
    <Card
      size="small"
      title={
        <Space>
          <Badge status={a.enabled ? "processing" : "default"} />
          <span>{a.nickname || "未命名"}</span>
          <Tooltip title={`UID: ${a.uid}`}>
            <Tag className="wm-mono">{uidTail}</Tag>
          </Tooltip>
        </Space>
      }
      extra={<Switch size="small" checked={a.enabled} onChange={onToggle} />}
      actions={[
        <Tooltip title="刷新积分" key="r">
          <ReloadOutlined onClick={onRefresh} />
        </Tooltip>,
        <Tooltip title="积分清单" key="l">
          <ProfileOutlined onClick={onLedger} />
        </Tooltip>,
        <Tooltip title="编辑标签" key="t">
          <EditOutlined onClick={onTags} />
        </Tooltip>,
        <Popconfirm
          key="d"
          title="确定删除该账号？"
          description="仅移除 More 记录，不影响官方登录文件。"
          onConfirm={onDelete}
          okText="删除"
          cancelText="取消"
        >
          <DeleteOutlined />
        </Popconfirm>,
      ]}
    >
      <Space direction="vertical" style={{ width: "100%" }} size={8}>
        <Space size={4} wrap>
          <Tag>{sourceLabel[a.source] || a.source}</Tag>
          <Tag color={a.account_type === "enterprise" ? "gold" : "blue"}>
            {a.account_type === "enterprise" ? "企业" : "个人"}
          </Tag>
          {a.auth_invalid ? (
            <Tag color="red">登录已失效</Tag>
          ) : a.has_local_token ? (
            <Tag color="green">凭证就绪</Tag>
          ) : (
            <Tag color="red">需重新授权</Tag>
          )}
          {a.today_checked_in && <Tag color="purple">今日已签</Tag>}
          {a.streak_days > 0 && <Tag>连续 {a.streak_days} 天</Tag>}
        </Space>

        <Space size={8} wrap style={{ fontSize: 12 }}>
          <span style={{ opacity: 0.75 }}>用途标签：</span>
          <Select
            size="small"
            value={a.pool_tag || "general"}
            style={{ width: 200 }}
            onChange={(v) => void onPoolTag(v)}
            options={[
              { value: "general", label: "通用（反代与桌面共用）" },
              { value: "proxy", label: "反代专用（推荐号池）" },
              { value: "desktop", label: "桌面端专用（反代可避让）" },
            ]}
          />
        </Space>

        {a.auth_invalid && (
          <Alert
            type="error"
            showIcon
            message="refresh token 已失效，已停止自动选用"
            description={
              <div>
                <div style={{ fontSize: 12, marginBottom: 6 }}>{a.auth_invalid_reason || "官方返回凭证失效（如 12153）"}</div>
                <Space>
                  <Button size="small" type="primary" danger onClick={onReauth}>重新网页授权</Button>
                  <Button size="small" onClick={() => void onClearAuthInvalid()}>强制清除标记</Button>
                </Space>
              </div>
            }
          />
        )}

        {modelCooldowns.length > 0 && (
          <div style={{ fontSize: 12, background: "rgba(250,173,20,0.08)", borderRadius: 6, padding: 6 }}>
            <div style={{ marginBottom: 4 }}>限流冷却中（仅指定模型受影响）：</div>
            {modelCooldowns.map((m, i) => (
              <Tag key={i} color={m.isQuota ? "red" : "orange"} style={{ marginBottom: 2 }}>
                {m.model} · {m.isQuota ? "积分不足" : `${m.strikes}次429`} · 约剩 {Math.max(1, Math.ceil(m.remainSec / 60))} 分
              </Tag>
            ))}
            <Button type="link" size="small" style={{ padding: 0, marginLeft: 8 }} onClick={() => void onClearCooldown()}>
              一键解除冷却
            </Button>
          </div>
        )}

        {a.tags.length > 0 && (
          <Space size={4} wrap>
            {a.tags.map((t) => (
              <Tag key={t} color="cyan">
                {t}
              </Tag>
            ))}
          </Space>
        )}

        {q ? (
          <div>
            <div
              style={{
                display: "flex",
                alignItems: "baseline",
                justifyContent: "space-between",
              }}
            >
              <span>
                剩余{" "}
                <span style={{ fontSize: 22, fontWeight: 700 }}>
                  {fmtNum(q.remaining)}
                </span>{" "}
                <span style={{ opacity: 0.5, fontSize: 12 }}>/ {fmtNum(q.total)}</span>
              </span>
              {exp7Amount > 0 && <Tag color="orange">7 天内到期 {fmtNum(exp7Amount)}</Tag>}
            </div>
            <Progress
              percent={pct}
              status={pct < 15 ? "exception" : "normal"}
              showInfo={false}
            />
            <div style={{ fontSize: 12, opacity: 0.6 }}>
              已用 {fmtNum(q.used)} · 更新于 {fmtTime(q.updated_at)}
            </div>
            <div style={{ fontSize: 12, opacity: 0.75 }}>
              最近到期：{nearestValidExpire ? fmtExpire(nearestValidExpire).text : "无近期到期 / 长期有效"}
            </div>
            {(activeResources.length > 0 || usedUpCount > 0) && (
              <div style={{ marginTop: 4 }}>
                {activeResources.length > 0 && (
                  <a
                    style={{ fontSize: 12 }}
                    onClick={() => setOpen((v) => !v)}
                  >
                    {open ? "收起" : "展开"}可用积分明细（{activeResources.length}）
                  </a>
                )}
                {open && activeResources.length > 0 && (
                  <div
                    style={{
                      marginTop: 6,
                      border: "1px solid rgba(255,255,255,0.08)",
                      borderRadius: 6,
                      overflow: "hidden",
                    }}
                  >
                    <div style={{ maxHeight: 220, overflowY: "auto" }}>
                      {activeResources.map((r, i) => {
                        const e = fmtExpire(r.expire_at);
                        const color = r.expired
                          ? "#ff4d4f"
                          : r.expiring_soon
                            ? "#faad14"
                            : undefined;
                        return (
                          <div
                            key={r.package_code + r.name + (r.expire_at ?? "") + i}
                            style={{
                              display: "flex",
                              justifyContent: "space-between",
                              alignItems: "center",
                              padding: "4px 8px",
                              fontSize: 12,
                              gap: 8,
                            }}
                          >
                            <span style={{ opacity: 0.85 }}>{r.name}</span>
                            <span style={{ display: "flex", gap: 10 }}>
                              <b style={{ color }}>{fmtNum(r.remaining)}</b>
                              <span style={{ opacity: 0.55, color }}>{e.text}</span>
                            </span>
                          </div>
                        );
                      })}
                    </div>
                  </div>
                )}
                {usedUpCount > 0 && (
                  <div style={{ fontSize: 11, opacity: 0.45, marginTop: 4 }}>
                    另有 {usedUpCount} 笔已用完 · 完整记录见「积分清单」
                  </div>
                )}
              </div>
            )}
          </div>
        ) : (
          <div style={{ opacity: 0.5 }}>积分未同步，点击刷新</div>
        )}

        <div style={{ fontSize: 12, opacity: 0.6 }}>
          最近使用：{fmtTime(a.last_used_at)}
        </div>
      </Space>
    </Card>
  );
}
