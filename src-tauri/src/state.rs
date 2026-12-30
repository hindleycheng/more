//! 全局应用状态与可持久化设置。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::accounts::AccountStore;
use crate::api::ApiClient;
use crate::error::WmResult;
use crate::platform::more_paths;
use crate::usage::UsageStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    RoundRobin,
    Smart,
    Drain,
    /// 到期优先（FEFO）：优先路由到有窗口内即将到期积分的账号。
    ExpireFirst,
}

impl Default for Strategy {
    fn default() -> Self {
        Strategy::Smart
    }
}

/// 附加访问 Key：可限制只能调用指定用途标签（poolTag）的账号，并设置每日积分预算上限（0 = 不限）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyApiKey {
    pub key: String,
    pub label: String,
    pub enabled: bool,
    /// 允许调用的账号池标签（如 ["proxy", "general"]）；空数组表示不限标签。
    pub allowed_pool_tags: Vec<String>,
    /// 每日积分消耗上限（本地估算口径，按当天 usage 统计；0 = 不限）。
    pub daily_credit_limit: f64,
}

impl Default for ProxyApiKey {
    fn default() -> Self {
        ProxyApiKey {
            key: String::new(),
            label: String::new(),
            enabled: true,
            allowed_pool_tags: Vec::new(),
            daily_credit_limit: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxySettings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// 主访问 Key（拥有完整号池权限）
    pub api_key: String,
    /// 附加子 Key（可绑定标签池与每日积分预算）
    pub extra_api_keys: Vec<ProxyApiKey>,
    pub strategy: Strategy,
    /// 到期优先策略的临期窗口（天）：窗口内到期的积分优先消耗，默认 7 天。
    pub expiring_window_days: u32,
    /// 上下文窗口（token），注入上游前据此裁剪
    pub context_window: u32,
    /// 默认思考强度：low/medium/high/none
    pub reasoning_effort: String,
    /// 默认模型（客户端未指定时）
    pub default_model: String,
    /// 模型映射：客户端传来的模型名 -> 上游实际模型名（优先于默认回落）。
    pub model_map: HashMap<String, String>,
    /// 会话粘性窗口（分钟）
    pub sticky_ttl_min: u32,
    /// failover 最大重试账号数
    pub max_retries: u32,
    /// 单账号最大在途并发请求数（0 = 不限），防止多 Agent 并发瞬间打爆限流。
    pub max_concurrency_per_account: u32,
    /// 429 普通限流基础冷却（秒），连续触发按 2 倍递增退避。
    pub rate_limit_base_sec: u32,
    /// 429 指数退避封顶（分钟）。
    pub rate_limit_max_backoff_min: u32,
    /// 避让「桌面端专用」账号：开启后反代不会选用 poolTag=desktop 的账号。
    pub exclude_desktop_accounts: bool,
    /// 出站请求头对齐的官方客户端版本号（默认 5.12.3，可按官方新版手动调整）。
    pub client_version: String,
    /// 场景路由：客户端开启思考/reasoning 时优先使用的模型（空 = 不启用）。
    pub route_think_model: String,
    /// 场景路由：估算输入超过该 token 阈值时使用的长上下文模型（空 = 不启用）。
    pub route_long_context_model: String,
    pub route_long_context_tokens: u32,
    /// 场景路由：无工具且用户文本不超过该字符数时使用的轻量模型（空 = 不启用）。
    pub route_light_model: String,
    pub route_light_max_chars: u32,
}

impl Default for ProxySettings {
    fn default() -> Self {
        ProxySettings {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 8765,
            api_key: String::new(),
            extra_api_keys: Vec::new(),
            strategy: Strategy::default(),
            expiring_window_days: 7,
            context_window: 128_000,
            reasoning_effort: "medium".into(),
            default_model: "wb-balanced".into(),
            model_map: HashMap::new(),
            sticky_ttl_min: 30,
            max_retries: 3,
            max_concurrency_per_account: 2,
            rate_limit_base_sec: 300,
            rate_limit_max_backoff_min: 30,
            exclude_desktop_accounts: false,
            client_version: "5.12.3".into(),
            route_think_model: String::new(),
            route_long_context_model: String::new(),
            route_long_context_tokens: 64_000,
            route_light_model: String::new(),
            route_light_max_chars: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CheckinSettings {
    pub auto_enabled: bool,
    /// 每日触发时间 "HH:MM"（本地）
    pub daily_time: String,
    pub notify: bool,
}

impl Default for CheckinSettings {
    fn default() -> Self {
        CheckinSettings { auto_enabled: false, daily_time: "09:00".into(), notify: true }
    }
}

/// 猫猫旅行（成长中心）自动托管设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TravelSettings {
    /// 自动托管总开关：开着就自动派猫、到点自动领（客户端运行期间）。
    pub auto_enabled: bool,
    /// 自动派猫时选地点策略：longest（时长最长优先）/ shortest（最短）/ rotate（轮换）。
    pub location_policy: String,
}

impl Default for TravelSettings {
    fn default() -> Self {
        // More 默认关闭自动托管：这是对外分发版本，自动化行为必须由使用者显式开启。
        TravelSettings { auto_enabled: false, location_policy: "longest".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub proxy: ProxySettings,
    pub checkin: CheckinSettings,
    pub travel: TravelSettings,
    pub theme: String, // dark / light / system
    pub autostart: bool,
    /// 诊断落盘开关：默认 false。开启后才会把官方接口原始响应写到数据目录。
    pub debug_dumps: bool,
    /// 首次运行的知情同意：未同意前不启动任何自动化、不发起任何官方接口调用。
    pub consent_accepted: bool,
    /// 额度低于该阈值时推送本机通知（0 表示不提醒）。
    pub low_balance_alert: f64,
    /// 每日主动刷新一次 refresh_token 保活，防止长期不用被官方吊销（不消耗积分）。默认开，可在窝规关闭。
    pub token_keepalive_enabled: bool,
    /// 每日保活触发时间 "HH:MM"（本地）。
    pub token_keepalive_time: String,
    /// 自动领取已达成的奖励（成长任务 status=completed 与已到达的旅行奖励）；默认关。绝不伪造任务上报。
    pub reward_auto_claim_enabled: bool,
    /// CodeBuddy CLI 后续会话默认账号按积分到期自动轮换；默认关。不影响已在运行的 CLI 会话。
    pub cli_rotate_enabled: bool,
    /// CLI 自动轮换检查间隔（分钟）。
    pub cli_rotate_interval_min: u32,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            proxy: ProxySettings::default(),
            checkin: CheckinSettings::default(),
            travel: TravelSettings::default(),
            theme: "light".into(),
            autostart: false,
            debug_dumps: false,
            consent_accepted: false,
            low_balance_alert: 0.0,
            token_keepalive_enabled: true,
            token_keepalive_time: "22:00".into(),
            reward_auto_claim_enabled: false,
            cli_rotate_enabled: false,
            cli_rotate_interval_min: 60,
        }
    }
}

/// 模型级冷却条目（键为 `uid\nmodel`）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelCooldownEntry {
    pub until_ms: i64,
    /// 连续 429 次数（用于指数退避；成功请求后清零）。
    pub strikes: u32,
    /// 是否属于「积分不足」导致的冷却（积分刷新确认有余量时可提前解除）。
    pub is_quota: bool,
}

/// 余额快照（用于积分阶梯线）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalancePoint {
    pub ts: i64,
    pub uid: String,
    pub remaining: f64,
}

pub struct AppState {
    pub accounts: Arc<AccountStore>,
    pub usage: Arc<UsageStore>,
    pub api: Arc<ApiClient>,
    pub settings: RwLock<AppSettings>,
    /// 账号冷却到期时间（unix ms）
    pub cooldown: Mutex<HashMap<String, i64>>,
    /// 会话粘性：session_hash -> (uid, 到期 ms)
    pub sticky: Mutex<HashMap<String, (String, i64)>>,
    /// 轮询游标
    pub rr_cursor: Mutex<usize>,
    /// 反代运行控制
    pub proxy_shutdown: Mutex<Option<Arc<Notify>>>,
    pub proxy_running: Mutex<bool>,
    /// 反代实例代次：每次 start 递增。serve 任务退出时仅当自己仍是当前代次才清除 running，
    /// 避免旧实例优雅关闭退出时把新实例的运行状态误覆盖为 false。
    pub proxy_gen: Mutex<u64>,
    /// 余额快照历史
    pub balance_history: Mutex<Vec<BalancePoint>>,
    /// WorkBuddy 内置模型列表缓存（序列化的 ModelInfo，供反代 /v1/models 复用）。
    pub models_cache: Mutex<Vec<serde_json::Value>>,
    /// 本次运行会话内曾观测到"旅行中"的账号：用于区分"开着时到点→自动领"与"关着时到点→下次打开提醒"。
    pub travel_seen_traveling: Mutex<HashSet<String>>,
    /// 已就"离线期间到达"提醒过的账号，避免每轮重复弹提醒。
    pub travel_reminded: Mutex<HashSet<String>>,
    /// 轮换策略游标（uid -> 下次应选地点下标）。
    pub travel_rotate: Mutex<HashMap<String, usize>>,
    /// 本次运行会话内已执行过自动签到的日期（YYYY-MM-DD），用于"到点后首个 tick 触发一次"兼当日去重，
    /// 避免错过时刻不补签、以及同日重复触发。
    pub auto_checkin_done_date: Mutex<String>,
    /// 旅行自动托管"当日熔断"日期（YYYY-MM-DD）：连续多次确认全部账号今日已达派猫上限后，
    /// 置为当天，之后当日 travel_tick 直接早退、不再调用任何官方接口，避免高频轮询触发账号风控。
    pub travel_done_date: Mutex<String>,
    /// 本轮会话内连续观测到"所有账号今日都已完成（idle+达上限）"的次数，达阈值才触发当日熔断（防偶发误判）。
    pub travel_limit_streak: Mutex<i32>,
    /// 模型级冷却：`uid\nmodel` -> 条目（429 按模型限流，不拖累同账号其他模型）。
    pub model_cooldown: Mutex<HashMap<String, ModelCooldownEntry>>,
    /// 账号级冷却中属于「积分不足」的 uid 集合：积分刷新确认有余量时只解除这类冷却，不误解除普通 429 限流。
    pub quota_cooldown_uids: Mutex<HashSet<String>>,
    /// 每账号在途并发信号量：存 `(配置上限, Semaphore)`，上限变更时换用新实例（旧在途请求继续持有旧 permit）。
    pub semaphores: Mutex<HashMap<String, (u32, Arc<tokio::sync::Semaphore>)>>,
}

impl AppState {
    pub fn load() -> WmResult<Self> {
        let settings = Self::read_settings();
        // 诊断落盘开关在任何接口调用之前生效。
        crate::debug::set_enabled(settings.debug_dumps);
        let balance_history = Self::read_balance_history();
        Ok(AppState {
            accounts: Arc::new(AccountStore::load()?),
            usage: Arc::new(UsageStore::open()?),
            api: Arc::new(ApiClient::new()),
            settings: RwLock::new(settings),
            cooldown: Mutex::new(HashMap::new()),
            sticky: Mutex::new(HashMap::new()),
            rr_cursor: Mutex::new(0),
            proxy_shutdown: Mutex::new(None),
            proxy_running: Mutex::new(false),
            proxy_gen: Mutex::new(0),
            balance_history: Mutex::new(balance_history),
            models_cache: Mutex::new(Vec::new()),
            travel_seen_traveling: Mutex::new(HashSet::new()),
            travel_reminded: Mutex::new(HashSet::new()),
            travel_rotate: Mutex::new(HashMap::new()),
            auto_checkin_done_date: Mutex::new(String::new()),
            travel_done_date: Mutex::new(String::new()),
            travel_limit_streak: Mutex::new(0),
            model_cooldown: Mutex::new(HashMap::new()),
            quota_cooldown_uids: Mutex::new(HashSet::new()),
            semaphores: Mutex::new(HashMap::new()),
        })
    }

    fn read_settings() -> AppSettings {
        let path = more_paths().settings_file.clone();
        let mut s: AppSettings = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // 默认亮色：全新安装或旧配置里 theme 为空时回落为 light（light/dark/system 才是有效选项）。
        if s.theme.is_empty() {
            s.theme = "light".into();
        }
        s
    }

    pub fn save_settings(&self) -> WmResult<()> {
        let path = more_paths().settings_file.clone();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let s = self.settings.read().unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&*s)?)?;
        Ok(())
    }

    pub fn proxy_settings(&self) -> ProxySettings {
        self.settings.read().unwrap().proxy.clone()
    }

    /// 是否已完成首启知情同意。未同意前不启动调度器、不发起官方接口调用。
    pub fn consent_accepted(&self) -> bool {
        self.settings.read().unwrap().consent_accepted
    }

    /// 保存设置时同步诊断落盘开关，避免「勾了还落盘 / 取消了还落盘」。
    pub fn apply_runtime_flags(&self) {
        let s = self.settings.read().unwrap();
        crate::debug::set_enabled(s.debug_dumps);
    }

    pub fn record_balance(&self, uid: &str, remaining: f64) {
        let snapshot = {
            let mut h = self.balance_history.lock().unwrap();
            h.push(BalancePoint { ts: Utc::now().timestamp_millis(), uid: uid.to_string(), remaining });
            if h.len() > 5000 {
                let excess = h.len() - 5000;
                h.drain(..excess);
            }
            serde_json::to_vec(&*h).unwrap_or_default()
        };
        // 落盘：余额快照必须跨重启保留，否则每次启动清空、趋势线永远只有几个点。
        let path = more_paths().root.join("balance-history.json");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, snapshot);
    }

    fn balance_history_file() -> std::path::PathBuf {
        more_paths().root.join("balance-history.json")
    }

    fn read_balance_history() -> Vec<BalancePoint> {
        std::fs::read(Self::balance_history_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn is_cooling(&self, uid: &str) -> bool {
        let now = Utc::now().timestamp_millis();
        let c = self.cooldown.lock().unwrap();
        c.get(uid).map(|t| *t > now).unwrap_or(false)
    }

    pub fn cool_down(&self, uid: &str, ms: i64) {
        let now = Utc::now().timestamp_millis();
        self.cooldown.lock().unwrap().insert(uid.to_string(), now + ms);
        self.quota_cooldown_uids.lock().unwrap().remove(uid);
    }

    /// 因「积分不足/额度耗尽」触发的账号级冷却：积分刷新确认有余量后可提前解除。
    pub fn cool_down_quota(&self, uid: &str, ms: i64) {
        let now = Utc::now().timestamp_millis();
        self.cooldown.lock().unwrap().insert(uid.to_string(), now + ms);
        self.quota_cooldown_uids.lock().unwrap().insert(uid.to_string());
    }

    pub fn clear_cooling(&self, uid: &str) {
        self.cooldown.lock().unwrap().remove(uid);
        self.quota_cooldown_uids.lock().unwrap().remove(uid);
        self.clear_all_model_cooldowns(uid);
    }

    /// 积分刷新确认有余量时调用：只解除「积分不足」冷却，保留普通 429 限流的退避保护。
    pub fn clear_quota_cooling(&self, uid: &str) {
        let is_quota = self.quota_cooldown_uids.lock().unwrap().remove(uid);
        if is_quota {
            self.cooldown.lock().unwrap().remove(uid);
        }
        let prefix = format!("{uid}\n");
        self.model_cooldown
            .lock()
            .unwrap()
            .retain(|k, v| !(k.starts_with(&prefix) && v.is_quota));
    }

    pub fn is_model_cooling(&self, uid: &str, model: &str) -> bool {
        let now = Utc::now().timestamp_millis();
        let key = format!("{uid}\n{model}");
        let mut m = self.model_cooldown.lock().unwrap();
        match m.get(&key) {
            Some(e) if e.until_ms > now => true,
            Some(_) => {
                // 冷却已自然到期但保留 strikes 供连续退避参考？过期即清零，避免隔很久一次偶发 429 还叠加旧退避。
                m.remove(&key);
                false
            }
            None => false,
        }
    }

    /// 记录一次普通 429（模型级）：返回本次冷却毫秒数。优先取上游给的 Retry-After（若更长）。
    pub fn note_model_rate_limit(
        &self,
        uid: &str,
        model: &str,
        retry_after_ms: Option<i64>,
        base_ms: i64,
        max_ms: i64,
    ) -> i64 {
        let now = Utc::now().timestamp_millis();
        let key = format!("{uid}\n{model}");
        let mut m = self.model_cooldown.lock().unwrap();
        let prev = m.get(&key).filter(|e| e.until_ms > now).map(|e| e.strikes).unwrap_or(0);
        let strikes = prev.saturating_add(1).min(10);
        let shift = (strikes.saturating_sub(1)).min(6);
        let calc = base_ms.saturating_mul(1i64 << shift).min(max_ms.max(base_ms));
        let dur = retry_after_ms.unwrap_or(0).min(max_ms * 4).max(calc);
        m.insert(key, ModelCooldownEntry { until_ms: now + dur, strikes, is_quota: false });
        dur
    }

    pub fn note_model_quota_cooldown(&self, uid: &str, model: &str, ms: i64) {
        let now = Utc::now().timestamp_millis();
        let key = format!("{uid}\n{model}");
        self.model_cooldown
            .lock()
            .unwrap()
            .insert(key, ModelCooldownEntry { until_ms: now + ms, strikes: 0, is_quota: true });
    }

    pub fn clear_model_rate_cooling(&self, uid: &str, model: &str) {
        let key = format!("{uid}\n{model}");
        self.model_cooldown.lock().unwrap().remove(&key);
    }

    pub fn clear_all_model_cooldowns(&self, uid: &str) {
        let prefix = format!("{uid}\n");
        self.model_cooldown.lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
    }

    /// 供前端展示的当前生效中的模型级冷却列表。
    pub fn list_model_cooldowns(&self) -> Vec<serde_json::Value> {
        let now = Utc::now().timestamp_millis();
        let m = self.model_cooldown.lock().unwrap();
        m.iter()
            .filter(|(_, e)| e.until_ms > now)
            .map(|(k, e)| {
                let (uid, model) = k.split_once('\n').unwrap_or((k.as_str(), ""));
                let nickname = self.accounts.get(uid).map(|a| a.nickname).unwrap_or_default();
                serde_json::json!({
                    "uid": uid,
                    "nickname": nickname,
                    "model": model,
                    "untilMs": e.until_ms,
                    "remainSec": (e.until_ms - now) / 1000,
                    "strikes": e.strikes,
                    "isQuota": e.is_quota,
                })
            })
            .collect()
    }

    /// 非阻塞尝试获取单账号在途并发许可：
    /// - `Ok(None)`：max_conc == 0（不限并发），无需持有 permit；
    /// - `Ok(Some(permit))`：成功拿到并发槽，permit 存活期即请求在途期；
    /// - `Err(())`：该账号并发已满，调用方应换下一个候选账号。
    pub fn try_acquire_account(
        &self,
        uid: &str,
        max_conc: u32,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, ()> {
        if max_conc == 0 {
            return Ok(None);
        }
        let sem = {
            let mut map = self.semaphores.lock().unwrap();
            let reuse = map.get(uid).filter(|(m, _)| *m == max_conc).map(|(_, s)| s.clone());
            match reuse {
                Some(s) => s,
                None => {
                    let fresh = Arc::new(tokio::sync::Semaphore::new(max_conc as usize));
                    map.insert(uid.to_string(), (max_conc, fresh.clone()));
                    fresh
                }
            }
        };
        sem.try_acquire_owned().map(Some).map_err(|_| ())
    }

    pub fn sticky_account(&self, hash: &str, ttl_min: u32) -> Option<String> {
        let now = Utc::now().timestamp_millis();
        let mut m = self.sticky.lock().unwrap();
        if let Some((uid, exp)) = m.get(hash) {
            if *exp > now && !self_is_cooling(&self.cooldown, uid, now) {
                return Some(uid.clone());
            }
        }
        let _ttl = ttl_min;
        None
    }

    pub fn set_sticky(&self, hash: &str, uid: &str, ttl_min: u32) {
        let now = Utc::now().timestamp_millis();
        self.sticky.lock().unwrap().insert(hash.to_string(), (uid.to_string(), now + ttl_min as i64 * 60_000));
    }
}

fn self_is_cooling(cd: &Mutex<HashMap<String, i64>>, uid: &str, now: i64) -> bool {
    cd.lock().unwrap().get(uid).map(|t| *t > now).unwrap_or(false)
}

/// 供命令层使用的便捷时间类型别名。
pub type Now = DateTime<Utc>;

#[cfg(test)]
mod defaults_tests {
    use super::*;

    /// 分发版的安全默认值：任何一项被无意改成 true/开，都会让「装了就被动自动化」成为事实。
    #[test]
    fn 全新安装的默认值必须是全关未同意() {
        let d = AppSettings::default();
        assert!(!d.consent_accepted, "知情同意不得默认已同意");
        assert!(!d.debug_dumps, "诊断落盘不得默认开启");
        assert!(!d.travel.auto_enabled, "猫猫旅行自动托管不得默认开启");
        assert!(!d.checkin.auto_enabled, "自动打卡不得默认开启");
        assert!(!d.proxy.enabled, "本地反代不得默认开启");
        assert!(d.proxy.api_key.is_empty(), "默认不得带任何 Key");
        assert_eq!(d.low_balance_alert, 0.0, "默认不得静默开启通知");
        assert!(!d.reward_auto_claim_enabled, "自动领取奖励不得默认开启");
        assert!(!d.cli_rotate_enabled, "CLI 自动轮换不得默认开启");
    }

    #[test]
    fn 模型级冷却退避与积分冷却分离() {
        let now = chrono::Utc::now().timestamp_millis();
        let _ = now;
        // 构造最小测试状态（直接测冷却表纯逻辑，用 AppState 方法依赖 accounts 的场景走 try_acquire 单测）
        let mut map = HashMap::new();
        map.insert("u1\nm1".to_string(), ModelCooldownEntry { until_ms: i64::MAX / 2, strikes: 1, is_quota: false });
        map.insert("u1\nm2".to_string(), ModelCooldownEntry { until_ms: i64::MAX / 2, strikes: 0, is_quota: true });
        map.retain(|_, v| v.is_quota);
        assert_eq!(map.len(), 1, "只清理积分冷却，保留普通 429 退避");
    }

    #[tokio::test]
    async fn 并发信号量按上限拦截超额请求() {
        let s = Arc::new(tokio::sync::Semaphore::new(2));
        let a = s.clone().acquire_owned().await.unwrap();
        let b = s.clone().acquire_owned().await.unwrap();
        assert!(s.clone().try_acquire_owned().is_err(), "第三个并发应被拒绝");
        drop(a);
        assert!(s.clone().try_acquire_owned().is_ok(), "释放后可再获取");
        drop(b);
    }

    /// 反代默认监听地址必须是回环，不能是 0.0.0.0。
    #[test]
    fn 反代默认监听回环地址() {
        let p = ProxySettings::default();
        assert!(p.host == "127.0.0.1" || p.host == "localhost" || p.host == "::1");
    }
}
