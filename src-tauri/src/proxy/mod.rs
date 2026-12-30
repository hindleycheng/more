//! 本地 OpenAI 兼容反向代理。
//! - 监听 127.0.0.1:<port>，校验 Bearer key
//! - /v1/chat/completions：多账号调度 + 会话粘性 + failover + 流式透传
//! - /v1/models、/v1/more/quota、/v1/more/health
//! 上游为 {domain}/v2/chat/completions（强制流式，非流式客户端自动组装）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{Local, TimeZone, Utc};
use once_cell::sync::Lazy;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::accounts::{self, Account};
use crate::api::{api_base, should_refresh};
use crate::error::{WmError, WmResult};
use crate::state::{AppState, ProxySettings, Strategy};
use crate::usage::RequestLog;

pub struct ProxyHandle;

/// 分发版硬性前置约束：宁可拒绝启动，也不把用户额度暴露出去。
///
/// 旧实现允许 `apiKey` 留空（留空即不校验），一旦端口被别的进程/别的用户访问，
/// 等于任何人可用该账号额度。More 不做这个默认。
pub fn preflight(ps: &ProxySettings) -> WmResult<()> {
    let host = ps.host.trim();
    let loopback = host == "localhost"
        || host == "::1"
        || host == "0"
        || host.starts_with("127.");
    if !loopback {
        return Err(WmError::Config(format!(
            "反代只允许绑定回环地址（127.0.0.1 / localhost / ::1），当前填写的是 {host}。绑定 0.0.0.0 或局域网地址会让同一网络内的其它设备直接消耗你的额度。"
        )));
    }
    let key = ps.api_key.trim();
    if key.is_empty() {
        return Err(WmError::Config(
            "反代启动被拒绝：API Key 为空。请填写一个至少 16 位的 Key（这个 Key 就是访问你额度的凭证）。".into(),
        ));
    }
    if key.chars().count() < 16 {
        return Err(WmError::Config(
            "反代启动被拒绝：API Key 太短，至少 16 位。建议用随机串。".into(),
        ));
    }
    if ps.port < 1024 {
        return Err(WmError::Config(format!(
            "反代端口建议使用 1024-65535 的高位端口，当前为 {}。", ps.port
        )));
    }
    Ok(())
}

/// 生成一个够长的随机 Key，供界面「一键生成」使用。
pub fn generate_key() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

/// 启动反代（若 settings.proxy.enabled）。返回是否已启动。
pub async fn maybe_start(state: Arc<AppState>) -> WmResult<bool> {
    let ps = state.proxy_settings();
    if !ps.enabled {
        return Ok(false);
    }
    start(state).await.map(|_| true)
}

pub async fn start(state: Arc<AppState>) -> WmResult<()> {
    if *state.proxy_running.lock().unwrap() {
        return Ok(());
    }
    let ps = state.proxy_settings();
    preflight(&ps)?;
    let bind = format!("{}:{}", ps.host, ps.port);

    // 先真正绑定端口再置 running，避免"乐观置位"导致状态与实际不符。
    // 带少量重试：重启时上一个实例的优雅关闭可能尚未释放端口。
    let mut listener = None;
    for attempt in 0..20 {
        match tokio::net::TcpListener::bind(&bind).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(e) => {
                if attempt == 19 {
                    return Err(WmError::Config(format!(
                        "反代无法绑定 {bind}：{e}。端口可能已被其它程序占用，请在设置里换一个端口。"
                    )));
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => {
            return Err(WmError::Config(format!(
                "反代无法绑定 {bind}：端口可能已被其它程序占用。"
            )))
        }
    };

    let notify = Arc::new(Notify::new());
    let my_gen = {
        let mut g = state.proxy_gen.lock().unwrap();
        *g += 1;
        *g
    };
    {
        *state.proxy_shutdown.lock().unwrap() = Some(notify.clone());
        *state.proxy_running.lock().unwrap() = true;
    }

    let app = build_router(state.clone());
    let st = state.clone();
    tokio::spawn(async move {
        let serve = axum::serve(listener, app)
            .with_graceful_shutdown(async move { notify.notified().await });
        if let Err(e) = serve.await {
            tracing::error!("反代退出: {e}");
        }
        // 仅当自己仍是当前活动代次时才清除 running，避免旧实例退出把新实例状态覆盖为 false。
        if *st.proxy_gen.lock().unwrap() == my_gen {
            *st.proxy_running.lock().unwrap() = false;
            st.proxy_shutdown.lock().unwrap().take();
        }
    });
    Ok(())
}

pub fn stop(state: &Arc<AppState>) {
    // 用 notify_one（会保留一个许可）而非 notify_waiters，避免"尚无等待者"时关闭信号丢失、端口不释放。
    if let Some(n) = state.proxy_shutdown.lock().unwrap().take() {
        n.notify_one();
    }
    *state.proxy_running.lock().unwrap() = false;
}

fn build_router(state: Arc<AppState>) -> Router {
    let authed = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(chat_completions))
        .route("/v1/models", get(list_models))
        .route("/v1/models/:id", get(get_model))
        .route("/v1/more/quota", get(quota_endpoint))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_key));

    Router::new()
        .route("/v1/more/health", get(health))
        .merge(authed)
        .with_state(state)
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
        )
}

// ---------- 鉴权中间件 ----------
async fn require_key(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let ps = state.proxy_settings();
    if !ps.api_key.is_empty() {
        let provided = req
            .headers()
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().strip_prefix("Bearer ").unwrap_or(s.trim()).to_string())
            .unwrap_or_default();
        if provided != ps.api_key {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"message": "无效的 API Key", "type": "auth_error"}})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

// ---------- 端点 ----------
async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let running = *state.proxy_running.lock().unwrap();
    Json(json!({
        "ok": true,
        "running": running,
        "platform": crate::platform::platform_name(),
        "accounts": state.accounts.all().len(),
    }))
}

async fn list_models(State(state): State<Arc<AppState>>) -> Json<Value> {
    // 优先返回已从 WorkBuddy 实时拉取并缓存的内置模型列表；
    // 尚未拉取时回落到本地配置的默认模型 + 别名映射，保证端点始终可用。
    let cached: Vec<Value> = state
        .models_cache
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": m.get("contextWindow").and_then(|v| v.as_i64()).unwrap_or(0),
                "owned_by": "workbuddy",
            })
        }))
        .collect();
    if !cached.is_empty() {
        return Json(json!({"object": "list", "data": cached}));
    }
    // 尚未拉取模型列表时，至少回落到默认模型，保证端点始终可用。
    let ps = state.proxy_settings();
    let data = vec![json!({"id": ps.default_model, "object": "model", "owned_by": "workbuddy"})];
    Json(json!({"object": "list", "data": data}))
}

async fn get_model(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Json<Value> {
    let _ = state.proxy_settings();
    Json(json!({"id": id, "object": "model", "owned_by": "workbuddy"}))
}

async fn quota_endpoint(State(state): State<Arc<AppState>>) -> Json<Value> {
    let list: Vec<Value> = state
        .accounts
        .all()
        .into_iter()
        .map(|a| {
            json!({
                "uid": a.uid,
                "nickname": a.nickname,
                "quota": a.quota,
                "enabled": a.enabled,
                "cooling": state.is_cooling(&a.uid),
            })
        })
        .collect();
    Json(json!({"accounts": list, "ts": Utc::now().to_rfc3339()}))
}

async fn chat_completions(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, &format!("请求体解析失败: {e}")),
    };

    let ps = state.proxy_settings();
    // 模型解析：客户端传什么就用什么，未传则用默认模型。
    // 若请求的模型不在已知列表中（例如用户误填 API Key 作为模型名），自动回落到默认模型。
    let requested_raw = req
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("")
        .to_string();
    let requested = if requested_raw.is_empty() || !is_known_model(&state, &requested_raw) {
        if !requested_raw.is_empty() && requested_raw != ps.default_model {
            tracing::warn!(
                "请求模型 {:?} 不在已知列表中，回落到默认模型 {:?}",
                requested_raw,
                ps.default_model
            );
        }
        ps.default_model.clone()
    } else {
        requested_raw
    };
    if let Some(obj) = req.as_object_mut() {
        obj.insert("model".into(), json!(requested));
    }
    apply_reasoning_default(&mut req, &ps);

    let is_stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let session_hash = session_key(&req, &headers);

    // 候选账号（按策略 + 粘性 + 冷却过滤）
    let candidates = select_candidates(&state, &session_hash);
    if candidates.is_empty() {
        return err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "没有可用账号：请在“账号管理”导入或授权账号，或检查积分是否耗尽",
        );
    }

    let mut last_err = String::from("无可用上游");
    for (idx, acc) in candidates.iter().enumerate() {
        match forward_once(&state, acc, req.clone(), is_stream, &ua, &session_hash, &requested).await {
            Ok(resp) => return resp,
            Err(e) => {
                last_err = e;
                // 决定是否需要换下一个账号
                if idx + 1 >= ps.max_retries as usize {
                    break;
                }
            }
        }
    }
    err_resp(StatusCode::BAD_GATEWAY, &format!("所有账号转发失败：{last_err}"))
}

// ---------- 模型验证 ----------
/// 检查请求的模型名是否在已知列表中（缓存的模型列表 + 默认模型）。
/// 若缓存为空（尚未拉取过模型列表），视为"全部放行"避免误拦。
fn is_known_model(state: &Arc<AppState>, model: &str) -> bool {
    let ps = state.proxy_settings();
    if model == ps.default_model {
        return true;
    }
    let cache = state.models_cache.lock().unwrap();
    // 缓存为空时不做校验，放行（避免启动初期误拦）
    if cache.is_empty() {
        return true;
    }
    cache.iter().any(|m| {
        m.get("id").and_then(|i| i.as_str()) == Some(model)
    })
}

// ---------- 调度 ----------
const DAY_MS: i64 = 24 * 3600 * 1000;
/// 普通 429 限流冷却（5 分钟）；期间若积分刷新确认有余量会提前解除。
const RATE_LIMIT_COOLDOWN_MS: i64 = 5 * 60_000;
/// 明确积分不足/额度耗尽冷却（30 分钟）；每次积分刷新确认有效余额 > 0 即提前解除。
const QUOTA_EXHAUSTED_COOLDOWN_MS: i64 = 30 * 60_000;

/// 自上次积分快照以来，本地反代已消耗的真实积分（uid -> (快照 updated_at 毫秒, 累计消耗积分)）。
/// 积分后台每 10 分钟才刷一次，用上游流返回的真实 `usage.credit` 做请求间扣减估算，
/// 避免把一个快过期小批次或余额已见底的账号在两次刷新间隙里一直猛打。
static CREDIT_DELTA: Lazy<Mutex<HashMap<String, (i64, f64)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn select_candidates(state: &Arc<AppState>, session_hash: &str) -> Vec<Account> {
    let ps = state.proxy_settings();
    let mut enabled: Vec<Account> = state
        .accounts
        .enabled_accounts()
        .into_iter()
        .filter(|a| accounts::load_token(&a.uid).is_some())
        .collect();
    if enabled.is_empty() {
        return Vec::new();
    }
    enabled.retain(|a| !state.is_cooling(&a.uid));
    if enabled.is_empty() {
        // 全在冷却则放行全部有凭证的账号，给一次机会
        enabled = state
            .accounts
            .enabled_accounts()
            .into_iter()
            .filter(|a| accounts::load_token(&a.uid).is_some())
            .collect();
    }

    let sticky_uid = state.sticky_account(session_hash, ps.sticky_ttl_min);
    let mut ordered = match ps.strategy {
        Strategy::RoundRobin => {
            let mut c = state.rr_cursor.lock().unwrap();
            let n = enabled.len().max(1);
            let start = *c % n;
            *c = c.wrapping_add(1);
            let mut v = enabled;
            v.rotate_left(start);
            v
        }
        Strategy::Drain => {
            // 集中消耗余额最少的
            let mut v = enabled;
            v.sort_by(|a, b| remaining(a).partial_cmp(&remaining(b)).unwrap_or(Ordering::Equal));
            v
        }
        Strategy::Smart => {
            // 余额多的优先
            let mut v = enabled;
            v.sort_by(|a, b| remaining(b).partial_cmp(&remaining(a)).unwrap_or(Ordering::Equal));
            v
        }
        Strategy::ExpireFirst => {
            let deltas = local_credit_deltas(&enabled);
            order_expire_first(
                enabled,
                ps.expiring_window_days,
                Utc::now().timestamp_millis(),
                &deltas,
                sticky_uid.as_deref(),
            )
        }
    };

    // 非到期优先策略：先做策略排序/轮询，再把粘性账号置顶。
    // （旧实现先置顶再排序，Smart/Drain/RoundRobin 会把置顶冲掉，属于 bug。）
    if ps.strategy != Strategy::ExpireFirst {
        promote_sticky(&mut ordered, sticky_uid.as_deref());
    }

    if let Some(top) = ordered.first() {
        tracing::info!(
            "选号：策略 {:?}，首选 {}（候选 {} 个）",
            ps.strategy,
            top.nickname,
            ordered.len()
        );
    }
    ordered
}

fn promote_sticky(list: &mut Vec<Account>, sticky_uid: Option<&str>) {
    let Some(uid) = sticky_uid else { return };
    if let Some(pos) = list.iter().position(|a| a.uid == uid) {
        if pos > 0 {
            let acc = list.remove(pos);
            list.insert(0, acc);
        }
    }
}

fn local_credit_deltas(accounts: &[Account]) -> HashMap<String, f64> {
    let map = CREDIT_DELTA.lock().unwrap();
    let mut out = HashMap::with_capacity(accounts.len());
    for a in accounts {
        let Some(q) = &a.quota else { continue };
        let ts = q.updated_at.timestamp_millis();
        if let Some((dts, used)) = map.get(&a.uid) {
            if *dts == ts {
                out.insert(a.uid.clone(), *used);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ExpiryRank {
    /// 0 = 窗口内即将到期且有余量；1 = 其他有余量或余额未知；2 = 已知无可用余额。
    tier: u8,
    /// 最近有效到期时间（仅正余量、未过期批次；无则 i64::MAX）。
    next_expire: i64,
    /// 窗口内即将到期积分的估算剩余（扣除本地已消耗）。
    expiring_remaining: f64,
    /// 剔除已过期批次后的总可用剩余估算（扣除本地已消耗）。
    valid_remaining: f64,
}

fn expiry_rank(a: &Account, window_ms: i64, now_ms: i64, consumed_delta: f64) -> ExpiryRank {
    let Some(q) = &a.quota else {
        // 从未拉到过快照：归第二梯队并按 0 余额参与排序，排在已知正余额之后、已知零余额之前。
        return ExpiryRank {
            tier: 1,
            next_expire: i64::MAX,
            expiring_remaining: 0.0,
            valid_remaining: 0.0,
        };
    };
    let mut window_exp_raw = 0.0;
    for r in &q.resources {
        if r.remaining <= 0.0 || r.expired {
            continue;
        }
        if let Some(e) = r.expire_at {
            if e > now_ms && e.saturating_sub(now_ms) <= window_ms {
                window_exp_raw += r.remaining;
            }
        }
    }
    let next_expire = q.valid_soonest_expire_at(now_ms).unwrap_or(i64::MAX);
    let raw_valid = q.valid_remaining_at(now_ms);
    let valid_remaining = (raw_valid - consumed_delta).max(0.0);
    let expiring_remaining = (window_exp_raw - consumed_delta).max(0.0);

    let tier = if window_exp_raw > 0.0 {
        0
    } else if valid_remaining > 0.0 {
        1
    } else {
        2
    };
    ExpiryRank { tier, next_expire, expiring_remaining, valid_remaining }
}

fn compare_expiry_rank(a: &ExpiryRank, b: &ExpiryRank) -> Ordering {
    a.tier.cmp(&b.tier).then_with(|| match a.tier {
        0 => a
            .next_expire
            .cmp(&b.next_expire)
            .then_with(|| b.expiring_remaining.partial_cmp(&a.expiring_remaining).unwrap_or(Ordering::Equal))
            .then_with(|| b.valid_remaining.partial_cmp(&a.valid_remaining).unwrap_or(Ordering::Equal)),
        1 => b.valid_remaining.partial_cmp(&a.valid_remaining).unwrap_or(Ordering::Equal),
        // tier 2 全部估算余额为 0，返回 Equal 让稳定排序保持原有顺序
        _ => Ordering::Equal,
    })
}

fn same_local_day(a: i64, b: i64) -> bool {
    if a == i64::MAX || b == i64::MAX {
        return false;
    }
    match (Local.timestamp_millis_opt(a).single(), Local.timestamp_millis_opt(b).single()) {
        (Some(da), Some(db)) => da.date_naive() == db.date_naive(),
        _ => false,
    }
}

/// 到期优先纯排序（不依赖 AppState，便于单测）：
/// - 第一梯队：窗口内有将到期积分的账号，按最近到期升序、到期剩余多者优先；
/// - 第二梯队：其余有余量或余额未知的账号，按有效剩余降序；
/// - 第三梯队：估算已无可用余额的账号沉底兜底；
/// - 粘性只在同一梯队内生效：第一梯队还要求最近到期在**同一自然日**且估算临期剩余 > 0，
///   避免跨到期日锁死在旧账号，也避免同日多个账号间每请求乱跳。
fn order_expire_first(
    mut list: Vec<Account>,
    window_days: u32,
    now_ms: i64,
    consumed: &HashMap<String, f64>,
    sticky_uid: Option<&str>,
) -> Vec<Account> {
    let window_ms = window_days.max(1) as i64 * DAY_MS;
    let ranks: HashMap<String, ExpiryRank> = list
        .iter()
        .map(|a| {
            let delta = consumed.get(&a.uid).copied().unwrap_or(0.0);
            (a.uid.clone(), expiry_rank(a, window_ms, now_ms, delta))
        })
        .collect();
    list.sort_by(|a, b| compare_expiry_rank(&ranks[&a.uid], &ranks[&b.uid]));

    if let Some(suid) = sticky_uid {
        if let Some(pos) = list.iter().position(|a| a.uid == suid) {
            if pos > 0 {
                let rf = &ranks[&list[0].uid];
                let rs = &ranks[&list[pos].uid];
                let can_promote = rs.tier == rf.tier
                    && match rf.tier {
                        0 => rs.expiring_remaining > 0.0 && same_local_day(rf.next_expire, rs.next_expire),
                        _ => true,
                    };
                if can_promote {
                    let acc = list.remove(pos);
                    list.insert(0, acc);
                }
            }
        }
    }
    list
}

fn remaining(a: &Account) -> f64 {
    a.quota.as_ref().map(|q| q.remaining).unwrap_or(f64::MAX)
}

fn session_key(req: &Value, headers: &HeaderMap) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    if let Some(sid) = headers.get("x-session-id").and_then(|v| v.to_str().ok()) {
        h.update(sid.as_bytes());
    } else if let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) {
        // 首条 user 内容
        for m in msgs {
            if m.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(c) = m.get("content") {
                    h.update(c.to_string().as_bytes());
                }
                break;
            }
        }
    }
    let digest = h.finalize();
    hex::encode(&digest[..12])
}

fn apply_reasoning_default(req: &mut Value, ps: &crate::state::ProxySettings) {
    if req.get("reasoning_effort").is_some() || req.get("thinking").is_some() {
        return; // 客户端已指定
    }
    if !ps.reasoning_effort.is_empty() && ps.reasoning_effort != "none" {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("reasoning_effort".into(), json!(ps.reasoning_effort));
        }
    }
}

// ---------- 转发 ----------
async fn forward_once(
    state: &Arc<AppState>,
    acc: &Account,
    req: Value,
    is_stream: bool,
    ua: &str,
    session_hash: &str,
    model: &str,
) -> Result<Response, String> {
    let mut tokens = accounts::load_token(&acc.uid).ok_or_else(|| "缺少 token".to_string())?;

    // 过期则刷新
    if should_refresh(&tokens) && !tokens.refresh_token.is_empty() {
        match state.api.refresh_token(&tokens).await {
            Ok(nt) => {
                let _ = accounts::store_token(&acc.uid, &nt);
                tokens = nt;
            }
            Err(e) => tracing::warn!("刷新 token 失败({}): {e}", acc.uid),
        }
    }

    // 正确上游路径：{domain}/v2/chat/completions（不支持非流式，必须强制 stream）
    let url = format!("{}/v2/chat/completions", api_base(&tokens));
    let mut upstream_req = req.clone();
    if let Some(obj) = upstream_req.as_object_mut() {
        obj.insert("stream".into(), json!(true));
        // 确保上游在流式结束时返回 usage（含真实 credit 积分）
        let so = obj.entry("stream_options").or_insert_with(|| json!({}));
        if let Some(so_obj) = so.as_object_mut() {
            so_obj.insert("include_usage".into(), json!(true));
        }
    }

    let http = &state.api;
    let started = Utc::now().timestamp_millis();
    let resp = http
        .post_chat_async(&url, &tokens, &upstream_req)
        .await
        .map_err(|e| format!("网络错误: {e}"))?;

    let status = resp.status();
    let code = status.as_u16();

    // 401：鉴权失效冷却 10 分钟并换号（重新授权/积分刷新确认有余量后自动解除）；
    // 429/积分耗尽：冷却并换号（积分刷新确认有余量后提前解除冷却）。
    if code == 401 {
        state.cool_down(&acc.uid, 10 * 60_000);
        tracing::warn!("账号 {} 鉴权失效(401)，冷却 10 分钟", acc.nickname);
        return Err(format!("账号 {} 鉴权失效(401)", acc.uid));
    }
    if !status.is_success() {
        let txt = resp.text().await.unwrap_or_default();
        if code == 429 || is_quota_exhausted_text(&txt) {
            let exhausted = is_quota_exhausted_text(&txt);
            let cooldown = if exhausted { QUOTA_EXHAUSTED_COOLDOWN_MS } else { RATE_LIMIT_COOLDOWN_MS };
            state.cool_down(&acc.uid, cooldown);
            tracing::warn!("账号 {} 触发冷却 {} 秒（HTTP {code}，积分不足={exhausted}）", acc.uid, cooldown / 1000);
            return Err(format!("账号 {} 限流/积分不足({code})", acc.uid));
        }
        dump_chat_debug(&upstream_req, code, &txt);
        let head: String = txt.chars().take(200).collect();
        return Err(format!("上游 {code}: {head}"));
    }

    state.clear_cooling(&acc.uid);
    let _ = state.accounts.touch_used(&acc.uid);
    state.set_sticky(session_hash, &acc.uid, state.proxy_settings().sticky_ttl_min);

    if is_stream {
        stream_response(state, acc, model, started, resp, upstream_req.clone()).await
    } else {
        // 上游强制流式，这里收集 SSE 并组装为完整 JSON 返回给非流式客户端
        sse_to_json_response(state, acc, model, started, resp, ua, upstream_req.clone()).await
    }
}

/// 非 2xx 响应体里识别明确的额度/积分耗尽信号（只在非成功响应时读取 body，不影响流式透传）。
fn is_quota_exhausted_text(txt: &str) -> bool {
    let lower = txt.to_lowercase();
    [
        "insufficient_quota",
        "insufficient balance",
        "insufficient credits",
        "quota_exceeded",
        "余额不足",
        "积分不足",
        "额度不足",
        "积分已用尽",
        "额度已用尽",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// 上游强制流式，收集 SSE chunks 后组装为 OpenAI 非流式 JSON 响应。
async fn sse_to_json_response(
    state: &Arc<AppState>,
    acc: &Account,
    model: &str,
    started: i64,
    resp: reqwest::Response,
    ua: &str,
    req: Value,
) -> Result<Response, String> {
    let mut bytes_stream = resp.bytes_stream();
    let mut content_buf = String::new();
    let mut reasoning_buf = String::new();
    let mut usage = json!({});
    let mut completion_id = String::new();
    let mut created: i64 = 0;
    let mut finish_reason = String::new();

    while let Some(chunk) = bytes_stream.next().await {
        let chunk = chunk.map_err(|e| format!("流读取错误: {e}"))?;
        if let Ok(text) = std::str::from_utf8(&chunk) {
            for line in text.lines() {
                let payload = match line.strip_prefix("data:") {
                    Some(p) => p.trim(),
                    None => continue,
                };
                if payload == "[DONE]" || payload.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    if completion_id.is_empty() {
                        completion_id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        created = v.get("created").and_then(|x| x.as_i64()).unwrap_or(0);
                    }
                    if let Some(u) = v.get("usage") {
                        if !u.is_null() && u.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                            usage = u.clone();
                        }
                    }
                    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
                        if let Some(ch) = choices.first() {
                            if let Some(delta) = ch.get("delta") {
                                if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                                    content_buf.push_str(c);
                                }
                                if let Some(rc) = delta.get("reasoning_content").and_then(|x| x.as_str()) {
                                    reasoning_buf.push_str(rc);
                                }
                            }
                            if let Some(fr) = ch.get("finish_reason").and_then(|x| x.as_str()) {
                                if !fr.is_empty() {
                                    finish_reason = fr.to_string();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let latency = Utc::now().timestamp_millis() - started;
    // 诊断：非流式组装后，若命中拒绝/空内容/错误关键字，落盘供真机定位。
    if finish_reason.contains("refusal")
        || finish_reason == "content_filter"
        || content_buf.is_empty()
    {
        dump_chat_debug(&req, 200, &format!("finish_reason={finish_reason}\ncontent={content_buf}"));
    }
    log_usage(state, acc, model, &usage, latency, 0, 200, true, ua);

    let mut message = json!({"role": "assistant", "content": content_buf});
    if !reasoning_buf.is_empty() {
        message.as_object_mut().unwrap().insert("reasoning_content".into(), json!(reasoning_buf));
    }

    let out = json!({
        "id": if completion_id.is_empty() { format!("cmpl-{}", Utc::now().timestamp_millis()) } else { completion_id },
        "object": "chat.completion",
        "created": if created > 0 { created } else { Utc::now().timestamp() },
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": if finish_reason.is_empty() { "stop".to_string() } else { finish_reason }}],
        "usage": usage,
    });
    Ok(Json(out).into_response())
}

async fn stream_response(
    state: &Arc<AppState>,
    acc: &Account,
    model: &str,
    started: i64,
    resp: reqwest::Response,
    req: Value,
) -> Result<Response, String> {
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let state2 = state.clone();
    let acc_uid = acc.uid.clone();
    let model2 = model.to_string();

    // 后台任务：逐 chunk 透传 + 收集 usage
    tokio::spawn(async move {
        let mut bytes_stream = resp.bytes_stream();
        let mut usage = json!({});
        let mut ttft: i64 = 0;
        let mut first = true;
        // 区分“上游/超时导致的中断”与“客户端主动断开”：前者应记为失败，不能谎报成成功。
        let mut upstream_err = false;
        // 诊断用：累积原始 SSE 文本（上限 200KB），命中拒绝/错误关键字时落盘。
        let mut raw: Vec<u8> = Vec::new();
        let cap = 200_000usize;

        while let Some(chunk) = bytes_stream.next().await {
            match chunk {
                Ok(c) => {
                    if first && !c.is_empty() {
                        ttft = Utc::now().timestamp_millis() - started;
                        first = false;
                    }
                    scan_usage(&c, &mut usage);
                    if raw.len() < cap {
                        let take = (cap - raw.len()).min(c.len());
                        raw.extend_from_slice(&c[..take]);
                    }
                    if tx.send(Ok(c)).await.is_err() {
                        break; // 客户端已断开（正常，不算失败）
                    }
                }
                Err(e) => {
                    upstream_err = true;
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    break;
                }
            }
        }
        let latency = Utc::now().timestamp_millis() - started;
        let (status, ok): (i64, bool) = if upstream_err { (500, false) } else { (200, true) };
        // 命中安全拦截/错误关键字时落盘（REFUSAL 等），便于真机定位反代与内置的差异。
        let text = String::from_utf8_lossy(&raw).to_string();
        if upstream_err
            || text.contains("REFUSAL")
            || text.contains("refusal")
            || text.contains("content_filter")
            || text.contains("\"error\"")
        {
            dump_chat_debug(&req, status as u16, &text);
        }
        log_usage_by_uid(&state2, &acc_uid, &model2, &usage, latency, ttft, status, ok, "");
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok((headers, body).into_response())
}

fn scan_usage(chunk: &Bytes, usage: &mut Value) {
    // SSE 行：data: {json}
    if let Ok(text) = std::str::from_utf8(chunk) {
        for line in text.lines() {
            let payload = match line.strip_prefix("data:") {
                Some(p) => p.trim(),
                None => continue,
            };
            if payload == "[DONE]" || payload.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                if let Some(u) = v.get("usage") {
                    if !u.is_null() && u.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                        *usage = u.clone();
                    }
                }
            }
        }
    }
}

fn log_usage(
    state: &Arc<AppState>,
    acc: &Account,
    model: &str,
    usage: &Value,
    latency: i64,
    ttft: i64,
    status: i64,
    ok: bool,
    ua: &str,
) {
    log_usage_by_uid(state, &acc.uid, model, usage, latency, ttft, status, ok, ua);
}

fn log_usage_by_uid(
    state: &Arc<AppState>,
    uid: &str,
    model: &str,
    usage: &Value,
    latency: i64,
    ttft: i64,
    status: i64,
    ok: bool,
    ua: &str,
) {
    let g = |k: &str| usage.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    let prompt = g("prompt_tokens");
    let completion = g("completion_tokens");
    let total = {
        let t = g("total_tokens");
        if t > 0 { t } else { prompt + completion }
    };
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    // 优先使用上游返回的真实积分（credit 字段），仅字段不存在时回落到估算
    let credits = usage
        .get("credit")
        .and_then(|c| c.as_f64())
        .unwrap_or_else(|| total as f64 / 1000.0);
    if credits > 0.0 {
        // 记录自当前快照以来的本地真实消耗，供下次选号扣减估算（快照更新后自动清零重算）。
        let q_ts = state
            .accounts
            .get(uid)
            .and_then(|a| a.quota)
            .map(|q| q.updated_at.timestamp_millis())
            .unwrap_or(0);
        let mut m = CREDIT_DELTA.lock().unwrap();
        let entry = m.entry(uid.to_string()).or_insert((q_ts, 0.0));
        if entry.0 != q_ts {
            *entry = (q_ts, credits);
        } else {
            entry.1 += credits;
        }
    }
    let _ = state.usage.record(&RequestLog {
        ts: Utc::now().timestamp_millis(),
        uid: uid.to_string(),
        model: model.to_string(),
        session_hash: String::new(),
        source: "proxy".into(),
        prompt_tokens: prompt,
        completion_tokens: completion,
        reasoning_tokens: reasoning,
        cached_tokens: cached,
        total_tokens: total,
        credits,
        latency_ms: latency,
        ttft_ms: ttft,
        status,
        ok,
        ua: ua.to_string(),
    });
}

/// 诊断落盘：把反代实际发给上游的请求（已强制 stream，不含 token）+ 上游返回内容，
/// 在命中拒绝/错误时写入 More/proxy-chat-debug.json，供真机定位 REFUSAL 等问题。
fn dump_chat_debug(req: &Value, status: u16, resp_text: &str) {
    // 默认不落盘：诊断快照含用户提问原文，只在显式开启「诊断落盘」时写。
    if !crate::debug::enabled() {
        return;
    }
    let head: String = resp_text.chars().take(6000).collect();
    let obj = json!({
        "fired_at_local": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "status": status,
        "request": req,
        "response_text": head,
    });
    crate::debug::dump("proxy-chat-debug.json", &obj);
}

fn err_resp(code: StatusCode, msg: &str) -> Response {
    (
        code,
        Json(json!({"error": {"message": msg, "type": "proxy_error"}})),
    )
        .into_response()
}

#[cfg(test)]
mod preflight_tests {
    use super::preflight;
    use crate::state::ProxySettings;

    fn ps(host: &str, key: &str, port: u16) -> ProxySettings {
        ProxySettings {
            enabled: true,
            host: host.into(),
            port,
            api_key: key.into(),
            ..Default::default()
        }
    }

    #[test]
    fn 空key_短key_非回环地址_低位端口一律拒绝启动() {
        assert!(preflight(&ps("127.0.0.1", "", 8765)).is_err(), "空 Key 必须拒绝");
        assert!(preflight(&ps("127.0.0.1", "short", 8765)).is_err(), "过短 Key 必须拒绝");
        assert!(preflight(&ps("0.0.0.0", "0123456789abcdef", 8765)).is_err(), "0.0.0.0 必须拒绝");
        assert!(preflight(&ps("192.168.1.10", "0123456789abcdef", 8765)).is_err(), "局域网地址必须拒绝");
        assert!(preflight(&ps("127.0.0.1", "0123456789abcdef", 80)).is_err(), "低位端口应拒绝");
    }

    #[test]
    fn 回环加足够长的key才放行() {
        assert!(preflight(&ps("127.0.0.1", "0123456789abcdef", 8765)).is_ok());
        assert!(preflight(&ps("localhost", "0123456789abcdef", 18765)).is_ok());
        assert!(preflight(&ps("::1", "0123456789abcdef", 18765)).is_ok());
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::accounts::{QuotaResource, QuotaSnapshot};
    use chrono::Local;

    fn ts(y: i32, m: u32, d: u32, h: u32) -> i64 {
        Local.with_ymd_and_hms(y, m, d, h, 0, 0).single().unwrap().timestamp_millis()
    }

    fn res(rem: f64, exp: Option<i64>) -> QuotaResource {
        QuotaResource {
            package_code: "test".into(),
            name: "测试包".into(),
            used: 0.0,
            total: rem,
            remaining: rem,
            expire_at: exp,
            expired: exp.map(|e| e <= ts(2027, 1, 10, 12)).unwrap_or(false),
            expiring_soon: false,
        }
    }

    fn acc(uid: &str, resources: Vec<QuotaResource>) -> Account {
        let remaining: f64 = resources.iter().filter(|r| !r.expired).map(|r| r.remaining).sum();
        Account {
            uid: uid.into(),
            uin: String::new(),
            account_type: String::new(),
            nickname: uid.into(),
            source: "oauth".into(),
            tags: vec![],
            enabled: true,
            quota: Some(QuotaSnapshot {
                used: 0.0,
                total: remaining,
                remaining,
                plan: String::new(),
                soonest_expire_at: None,
                expiring_soon: false,
                resources,
                updated_at: Utc::now(),
            }),
            last_used_at: None,
            today_checked_in: false,
            streak_days: 0,
            has_local_token: true,
            created_at: Utc::now(),
        }
    }

    fn no_quota_acc(uid: &str) -> Account {
        let mut a = acc(uid, vec![]);
        a.quota = None;
        a
    }

    fn uids(v: &[Account]) -> Vec<&str> {
        v.iter().map(|a| a.uid.as_str()).collect()
    }

    #[test]
    fn 第一梯队按最近到期升序_同日不同时刻不误判() {
        let now = ts(2027, 1, 10, 12);
        let long = acc("long", vec![res(5000.0, None)]);
        let day2 = acc("day2", vec![res(1000.0, Some(ts(2027, 1, 12, 8)))]);
        let tmr_big = acc("tmr_big", vec![res(80.0, Some(ts(2027, 1, 11, 20)))]);
        let tmr_small = acc("tmr_small", vec![res(5.0, Some(ts(2027, 1, 11, 8))), res(500.0, None)]);

        let out = order_expire_first(vec![long, day2, tmr_big, tmr_small], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out), vec!["tmr_small", "tmr_big", "day2", "long"]);
    }

    #[test]
    fn 已过期但标志滞后的批次不算临期且不算有效余额() {
        let now = ts(2027, 1, 10, 12);
        // 标志位 expired=false 但到期时间在过去：必须视为已过期
        let stale = acc("stale_expired", vec![res(999.0, Some(now - 60_000))]);
        let long = acc("long_ok", vec![res(200.0, None)]);
        let exp = acc("expiring", vec![res(10.0, Some(now + 2 * DAY_MS))]);

        assert_eq!(stale.quota.as_ref().unwrap().valid_remaining_at(now), 0.0);
        let out = order_expire_first(vec![stale.clone(), long.clone(), exp.clone()], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out), vec!["expiring", "long_ok", "stale_expired"]);

        // 同一账号混有已过期大批次 + 1 小时后到期的有效小批次：
        // 有效余额只算 10（不含 999），最近到期取 1 小时后（不取过去的时间戳），排在 2 天后到期之前。
        let mixed = acc("mixed", vec![res(999.0, Some(now - 60_000)), res(10.0, Some(now + 3600_000))]);
        assert_eq!(mixed.quota.as_ref().unwrap().valid_remaining_at(now), 10.0);
        assert_eq!(mixed.quota.as_ref().unwrap().valid_soonest_expire_at(now), Some(now + 3600_000));
        let out2 = order_expire_first(vec![exp, long, stale, mixed], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out2), vec!["mixed", "expiring", "long_ok", "stale_expired"]);
    }

    #[test]
    fn 临期窗口天数可配置() {
        let now = ts(2027, 1, 10, 12);
        let d8 = acc("d8", vec![res(100.0, Some(now + 8 * DAY_MS))]);
        let long = acc("long", vec![res(500.0, None)]);

        let out7 = order_expire_first(vec![d8.clone(), long.clone()], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out7), vec!["long", "d8"], "8 天后到期不在 7 天窗口内，应排长期正余额之后");

        let out10 = order_expire_first(vec![d8, long], 10, now, &HashMap::new(), None);
        assert_eq!(uids(&out10), vec!["d8", "long"], "窗口放宽到 10 天后进入第一梯队");
    }

    #[test]
    fn 无快照账号不冒充无限余额_零余额沉底() {
        let now = ts(2027, 1, 10, 12);
        let unknown = no_quota_acc("unknown");
        let zero = acc("zero", vec![res(0.0, None)]);
        let pos = acc("pos", vec![res(120.0, None)]);

        let out = order_expire_first(vec![zero, unknown, pos], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out), vec!["pos", "unknown", "zero"]);
    }

    #[test]
    fn 本地真实消耗扣减影响同刻排序与余额见底() {
        let now = ts(2027, 1, 10, 12);
        let exp_at = now + 2 * 3600_000; // 同为今日 14:00
        let a = acc("a200", vec![res(200.0, Some(exp_at))]);
        let b = acc("b150", vec![res(150.0, Some(exp_at))]);
        // 另有第三账号 c 用于验证消费估算见底沉底
        let c = acc("c_small", vec![res(30.0, None)]);

        let out0 = order_expire_first(vec![b.clone(), a.clone()], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out0), vec!["a200", "b150"]);

        let mut used = HashMap::new();
        used.insert("a200".to_string(), 100.0); // 200 - 100 = 100 < 150
        let out1 = order_expire_first(vec![b, a], 7, now, &used, None);
        assert_eq!(uids(&out1), vec!["b150", "a200"]);

        // 无临期账号 c 本地已扣满 30 → 沉底到 tier 2，排在 unknown 后
        used.insert("c_small".to_string(), 30.0);
        let out2 = order_expire_first(vec![no_quota_acc("u"), c], 7, now, &used, None);
        assert_eq!(uids(&out2), vec!["u", "c_small"]);
    }

    #[test]
    fn 到期优先下粘性只在同一到期日梯队内生效() {
        let now = ts(2027, 1, 10, 12);
        let tmr_8 = acc("tmr_8", vec![res(50.0, Some(ts(2027, 1, 11, 8)))]);
        let tmr_20 = acc("tmr_20", vec![res(80.0, Some(ts(2027, 1, 11, 20)))]);
        let d2 = acc("d2", vec![res(80.0, Some(ts(2027, 1, 12, 8)))]);
        let long = acc("long", vec![res(900.0, None)]);
        let input = vec![tmr_8, tmr_20, d2, long];

        // 1. 粘性账号与首选同一天到期 → 允许置顶
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("tmr_20"));
        assert_eq!(uids(&out), vec!["tmr_20", "tmr_8", "d2", "long"]);

        // 2. 粘性账号明天后天才到期 → 不允许跨到期日置顶
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("d2"));
        assert_eq!(uids(&out), vec!["tmr_8", "tmr_20", "d2", "long"]);

        // 3. 第一梯队存在时，第二梯队的长期余额粘性账号不能抢位
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("long"));
        assert_eq!(uids(&out), vec!["tmr_8", "tmr_20", "d2", "long"]);

        // 4. 全是第二梯队（无临期）时，同梯队内粘性置顶生效
        let l1 = acc("l1", vec![res(500.0, None)]);
        let l2 = acc("l2", vec![res(800.0, None)]);
        let out = order_expire_first(vec![l1, l2], 7, now, &HashMap::new(), Some("l1"));
        assert_eq!(uids(&out), vec!["l1", "l2"]);
    }

    #[test]
    fn 非到期优先策略的粘性置顶不被排序冲掉() {
        let a = acc("a", vec![res(100.0, None)]);
        let b = acc("b", vec![res(500.0, None)]);
        let c = acc("c", vec![res(200.0, None)]);
        let mut sorted = vec![b, c, a]; // 已按余额降序
        promote_sticky(&mut sorted, Some("a"));
        assert_eq!(uids(&sorted), vec!["a", "b", "c"]);
        // 粘性账号不在候选里时不变
        promote_sticky(&mut sorted, Some("missing"));
        assert_eq!(uids(&sorted), vec!["a", "b", "c"]);
    }

    #[test]
    fn 积分耗尽文本识别不误伤上下文超限() {
        assert!(is_quota_exhausted_text("{\"error\":\"积分不足，请充值\"}"));
        assert!(is_quota_exhausted_text("Insufficient_Quota: insufficient balance"));
        assert!(!is_quota_exhausted_text("maximum context length exceeded"));
        assert!(!is_quota_exhausted_text("rate limit exceeded for model"));
    }

    #[test]
    fn 策略枚举序列化为_expire_first() {
        assert_eq!(serde_json::to_value(Strategy::ExpireFirst).unwrap(), serde_json::json!("expire-first"));
        let mut ps = crate::state::ProxySettings::default();
        assert_eq!(ps.expiring_window_days, 7);
        // 旧 settings.json 无 expiringWindowDays 字段时按默认 7 解析
        let v = serde_json::json!({});
        ps = serde_json::from_value(v).unwrap();
        assert_eq!(ps.expiring_window_days, 7);
        assert_eq!(ps.strategy, Strategy::Smart);
    }
}
