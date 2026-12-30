//! 本地 OpenAI + Anthropic 兼容反向代理。
//! - 监听 127.0.0.1:<port>，校验 Bearer / x-api-key（支持主 Key 与附加子 Key）
//! - /v1/chat/completions、/v1/completions：OpenAI 格式
//! - /v1/messages：Anthropic Messages 格式（Claude Code 直连）
//! - /v1/models、/v1/more/quota、/v1/more/health
//! 上游为 {domain}/v2/chat/completions（强制流式；非流式客户端在本地聚合）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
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
use tokio::sync::{Notify, OwnedSemaphorePermit};

use crate::accounts::{self, Account};
use crate::anthropic;
use crate::api::{api_base, is_refresh_invalid_error, should_refresh};
use crate::error::{WmError, WmResult};
use crate::state::{AppState, ProxySettings, Strategy};
use crate::usage::RequestLog;

pub struct ProxyHandle;

/// 当前请求匹配到的访问 Key 上下文（由中间件写入 extensions，子 Key 可限定账号标签池）。
#[derive(Debug, Clone)]
pub struct KeyContext {
    pub label: String,
    /// None = 不限标签；Some(tags) = 只允许调用 poolTag 在 tags 内的账号。
    pub allowed_pool_tags: Option<Vec<String>>,
    /// 非 None 时按该 Key 做每日积分预算统计（主 Key 为 None）。
    pub budget_key: Option<String>,
}

impl Default for KeyContext {
    fn default() -> Self {
        KeyContext { label: "master".into(), allowed_pool_tags: None, budget_key: None }
    }
}

/// 附加子 Key 每日已消耗积分估算（YYYY-MM-DD -> credits），跨天自动清零。
static KEY_DAILY_CREDIT: Lazy<Mutex<HashMap<String, (String, f64)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn today_key() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn key_used_today(k: &str) -> f64 {
    let m = KEY_DAILY_CREDIT.lock().unwrap();
    let d = today_key();
    m.get(k).filter(|(day, _)| *day == d).map(|(_, v)| *v).unwrap_or(0.0)
}

fn record_key_credit(k: Option<&str>, credits: f64) {
    let Some(k) = k else { return };
    if credits <= 0.0 {
        return;
    }
    let d = today_key();
    let mut m = KEY_DAILY_CREDIT.lock().unwrap();
    let e = m.entry(k.to_string()).or_insert((d.clone(), 0.0));
    if e.0 != d {
        *e = (d, credits);
    } else {
        e.1 += credits;
    }
}

/// 分发版硬性前置约束：宁可拒绝启动，也不把用户额度暴露出去。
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
    let mut seen_keys: Vec<String> = vec![key.to_string()];
    for ek in &ps.extra_api_keys {
        if ek.key.trim().is_empty() && !ek.enabled {
            continue;
        }
        let k = ek.key.trim();
        if k.chars().count() < 16 {
            return Err(WmError::Config(format!(
                "附加子 Key（{}）长度不足 16 位；不用的子 Key 请留空并关闭或删除。",
                ek.label
            )));
        }
        if seen_keys.iter().any(|x| x == k) {
            return Err(WmError::Config("附加子 Key 之间或与主 Key 存在重复，请确保每个 Key 唯一。".into()));
        }
        seen_keys.push(k.to_string());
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
        if *st.proxy_gen.lock().unwrap() == my_gen {
            *st.proxy_running.lock().unwrap() = false;
            st.proxy_shutdown.lock().unwrap().take();
        }
    });
    Ok(())
}

pub fn stop(state: &Arc<AppState>) {
    if let Some(n) = state.proxy_shutdown.lock().unwrap().take() {
        n.notify_one();
    }
    *state.proxy_running.lock().unwrap() = false;
}

fn build_router(state: Arc<AppState>) -> Router {
    let authed = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(chat_completions))
        .route("/v1/messages", post(messages_anthropic))
        // 兼容把 Base URL 填成 http://127.0.0.1:port/v1 的 Anthropic 客户端（SDK 会只拼 /messages）
        .route("/v1/messages/", post(messages_anthropic))
        .route("/messages", post(messages_anthropic))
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

// ---------- 鉴权中间件（支持 Authorization: Bearer 与 Anthropic 原生 x-api-key） ----------
fn extract_client_key(headers: &HeaderMap) -> String {
    if let Some(v) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() {
            let lower = t.to_lowercase();
            return if lower.starts_with("bearer ") { t[7..].trim().to_string() } else { t.to_string() };
        }
    }
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return v.trim().to_string();
    }
    String::new()
}

async fn require_key(State(state): State<Arc<AppState>>, mut req: axum::extract::Request, next: Next) -> Response {
    let ps = state.proxy_settings();
    let provided = extract_client_key(req.headers());
    let p = req.uri().path();
    let is_anthropic = p.ends_with("/v1/messages") || p.ends_with("/v1/messages/") || p.ends_with("/messages");

    let matched: Option<KeyContext> = if !ps.api_key.is_empty() && provided == ps.api_key {
        Some(KeyContext::default())
    } else {
        ps.extra_api_keys
            .iter()
            .find(|k| k.enabled && !k.key.trim().is_empty() && k.key.trim() == provided)
            .map(|k| KeyContext {
                label: if k.label.trim().is_empty() { k.key.trim().chars().take(6).collect() } else { k.label.clone() },
                allowed_pool_tags: if k.allowed_pool_tags.is_empty() { None } else { Some(k.allowed_pool_tags.clone()) },
                budget_key: Some(k.key.trim().to_string()),
            })
    };

    let Some(ctx) = matched else {
        return proxy_err(is_anthropic, StatusCode::UNAUTHORIZED, "无效的 API Key");
    };

    // 子 Key 每日积分预算检查
    for ek in &ps.extra_api_keys {
        if ek.enabled && ek.daily_credit_limit > 0.0 {
            if let Some(bk) = &ctx.budget_key {
                if ek.key.trim() == bk.as_str() && key_used_today(bk) >= ek.daily_credit_limit {
                    return proxy_err(
                        is_anthropic,
                        StatusCode::TOO_MANY_REQUESTS,
                        &format!("该 API Key 今日已用积分达到上限（{:.0}），明日自动恢复", ek.daily_credit_limit),
                    );
                }
            }
        }
    }

    req.extensions_mut().insert(ctx);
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
    let ps = state.proxy_settings();
    let mut ids: Vec<String> = vec![ps.default_model.clone()];
    for v in ps.model_map.values() {
        if !ids.contains(v) {
            ids.push(v.clone());
        }
    }
    let data: Vec<Value> = ids.into_iter().map(|id| json!({"id": id, "object": "model", "owned_by": "workbuddy"})).collect();
    Json(json!({"object": "list", "data": data}))
}

async fn get_model(Path(id): Path<String>) -> Json<Value> {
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
                "poolTag": a.pool_tag,
                "authInvalid": a.auth_invalid,
                "cooling": state.is_cooling(&a.uid),
            })
        })
        .collect();
    Json(json!({
        "accounts": list,
        "modelCooldowns": state.list_model_cooldowns(),
        "ts": Utc::now().to_rfc3339()
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseMode {
    OpenAiStream,
    OpenAiJson,
    AnthropicStream,
    AnthropicJson,
}

async fn chat_completions(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let headers = req.headers().clone();
    let key_ctx = req.extensions().get::<KeyContext>().cloned().unwrap_or_default();
    let body = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return proxy_err(false, StatusCode::BAD_REQUEST, &format!("读取请求体失败: {e}")),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return proxy_err(false, StatusCode::BAD_REQUEST, &format!("请求体解析失败: {e}")),
    };
    let mode = if v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false) {
        ResponseMode::OpenAiStream
    } else {
        ResponseMode::OpenAiJson
    };
    dispatch_chat(&state, v, &headers, key_ctx, mode, false).await
}

async fn messages_anthropic(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let headers = req.headers().clone();
    let key_ctx = req.extensions().get::<KeyContext>().cloned().unwrap_or_default();
    let body = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return proxy_err(true, StatusCode::BAD_REQUEST, &format!("读取请求体失败: {e}")),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return proxy_err(true, StatusCode::BAD_REQUEST, &format!("请求体解析失败: {e}")),
    };
    let client_stream = v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let ps = state.proxy_settings();
    let mut oreq = match anthropic::anthropic_to_openai(&v, &ps.default_model) {
        Ok(r) => r,
        Err(msg) => return proxy_err(true, StatusCode::BAD_REQUEST, &msg),
    };
    if client_stream {
        oreq.as_object_mut().unwrap().insert("stream".into(), json!(true));
    }
    let mode = if client_stream { ResponseMode::AnthropicStream } else { ResponseMode::AnthropicJson };
    dispatch_chat(&state, oreq, &headers, key_ctx, mode, true).await
}

async fn dispatch_chat(
    state: &Arc<AppState>,
    mut req: Value,
    headers: &HeaderMap,
    key_ctx: KeyContext,
    mode: ResponseMode,
    is_anthropic: bool,
) -> Response {
    let ps = state.proxy_settings();
    let requested = resolve_request_model(state, &ps, &req);
    if let Some(obj) = req.as_object_mut() {
        obj.insert("model".into(), json!(requested));
    }
    apply_reasoning_default(&mut req, &ps);

    let is_stream = matches!(mode, ResponseMode::OpenAiStream | ResponseMode::AnthropicStream);
    if let Some(obj) = req.as_object_mut() {
        obj.insert("stream".into(), json!(is_stream));
    }
    let session_hash = session_key(&req, headers);

    let candidates = select_candidates(state, &session_hash, &requested, &key_ctx);
    if candidates.is_empty() {
        return proxy_err(
            is_anthropic,
            StatusCode::SERVICE_UNAVAILABLE,
            "没有可用账号：请在猫口名册授权账号、检查账号是否已标记掉号或积分是否耗尽",
        );
    }

    let mut last_err = String::from("无可用上游");
    let mut failures = 0usize;
    let max_failures = (ps.max_retries as usize).max(1);
    let mut skipped_busy = 0usize;

    // 第一遍非阻塞抢并发槽；若全部账号并发槽都满，第二遍对队首账号短暂等待（20s 超时）避免误报。
    for pass in 0..2 {
        for acc in candidates.iter() {
            if failures >= max_failures {
                break;
            }
            let permit = if pass == 0 {
                match state.try_acquire_account(&acc.uid, ps.max_concurrency_per_account) {
                    Ok(p) => p,
                    Err(()) => {
                        skipped_busy += 1;
                        continue;
                    }
                }
            } else {
                if ps.max_concurrency_per_account == 0 {
                    None
                } else {
                    let sem = {
                        let map = state.semaphores.lock().unwrap();
                        map.get(&acc.uid).map(|(_, s)| s.clone())
                    };
                    match sem {
                        Some(s) => match tokio::time::timeout(
                            std::time::Duration::from_secs(20),
                            s.acquire_owned(),
                        )
                        .await
                        {
                            Ok(Ok(p)) => Some(p),
                            _ => {
                                failures += 1;
                                last_err = format!("账号 {} 排队等待并发超时", acc.nickname);
                                continue;
                            }
                        },
                        None => None,
                    }
                }
            };

            match forward_once(
                state,
                acc,
                req.clone(),
                is_stream,
                session_hash.clone(),
                &requested,
                permit,
            )
            .await
            {
                Ok(up) => {
                    return serve_upstream(state, up, requested.clone(), mode, key_ctx.clone(), headers).await;
                }
                Err(e) => {
                    last_err = e;
                    failures += 1;
                }
            }
        }
        if failures > 0 || skipped_busy == 0 {
            break;
        }
    }

    if failures == 0 && skipped_busy > 0 {
        return proxy_err(
            is_anthropic,
            StatusCode::SERVICE_UNAVAILABLE,
            "所有候选账号并发槽均满且等待超时，请稍后再试或调高单账号并发上限",
        );
    }
    proxy_err(is_anthropic, StatusCode::BAD_GATEWAY, &format!("所有账号转发失败：{last_err}"))
}

// ---------- 模型解析：模型映射 + 场景路由 + 已知模型校验 ----------
fn estimate_input_tokens(req: &Value) -> usize {
    let mut chars = 0usize;
    if let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            match m.get("content") {
                Some(Value::String(s)) => chars += s.chars().count(),
                Some(Value::Array(arr)) => {
                    for p in arr {
                        chars += p.get("text").and_then(|t| t.as_str()).map(|s| s.chars().count()).unwrap_or(0);
                    }
                }
                _ => {}
            }
        }
    }
    // 粗略经验估算：混合中英文平均约 2 字符/token（宁可略高估使长上下文更早切模型）。
    (chars / 2).max(1)
}

fn user_text_chars(req: &Value) -> usize {
    let mut chars = 0usize;
    if let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            if m.get("role").and_then(|r| r.as_str()) != Some("user") {
                continue;
            }
            match m.get("content") {
                Some(Value::String(s)) => chars += s.chars().count(),
                Some(Value::Array(arr)) => {
                    for p in arr {
                        chars += p.get("text").and_then(|t| t.as_str()).map(|s| s.chars().count()).unwrap_or(0);
                    }
                }
                _ => {}
            }
        }
    }
    chars
}

fn apply_model_map_and_router(req: &Value, ps: &ProxySettings) -> (String, bool) {
    let raw = req.get("model").and_then(|m| m.as_str()).unwrap_or("").trim();
    let mut explicit = false;
    let mut cur = if raw.is_empty() {
        ps.default_model.clone()
    } else {
        raw.to_string()
    };
    if let Some(mapped) = ps.model_map.get(raw).filter(|s| !s.trim().is_empty()) {
        cur = mapped.trim().to_string();
        explicit = true;
    }

    // 场景路由（显式配置优先于普通映射）
    let wants_think = req.get("thinking").map(|t| {
        if let Some(obj) = t.as_object() {
            obj.get("type").and_then(|x| x.as_str()) != Some("disabled")
        } else {
            t.as_bool().unwrap_or(false)
        }
    }).unwrap_or(false)
        || req
            .get("reasoning_effort")
            .and_then(|r| r.as_str())
            .map(|s| !s.is_empty() && s != "none")
            .unwrap_or(false);

    if wants_think && !ps.route_think_model.trim().is_empty() {
        return (ps.route_think_model.trim().to_string(), true);
    }
    if !ps.route_long_context_model.trim().is_empty()
        && ps.route_long_context_tokens > 0
        && estimate_input_tokens(req) >= ps.route_long_context_tokens as usize
    {
        return (ps.route_long_context_model.trim().to_string(), true);
    }
    if !ps.route_light_model.trim().is_empty() {
        let has_tools = req.get("tools").and_then(|t| t.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
        let msg_cnt = req.get("messages").and_then(|m| m.as_array()).map(|a| a.len()).unwrap_or(0);
        if !has_tools && msg_cnt <= 4 && user_text_chars(req) <= ps.route_light_max_chars as usize {
            return (ps.route_light_model.trim().to_string(), true);
        }
    }
    (cur, explicit)
}

fn resolve_request_model(state: &Arc<AppState>, ps: &ProxySettings, req: &Value) -> String {
    let (candidate, explicit) = apply_model_map_and_router(req, ps);
    if explicit || is_known_model(state, &candidate) {
        let raw_m = req.get("model").and_then(|m| m.as_str()).unwrap_or("");
        if !explicit && candidate != raw_m {
            tracing::info!("模型 {} 未识别，回落到 {}", raw_m, candidate);
        }
        return candidate;
    }
    tracing::warn!("请求模型 {:?} 不在已知列表中，回落到默认模型 {:?}", candidate, ps.default_model);
    ps.default_model.clone()
}

fn is_known_model(state: &Arc<AppState>, model: &str) -> bool {
    let ps = state.proxy_settings();
    if model == ps.default_model {
        return true;
    }
    let cache = state.models_cache.lock().unwrap();
    if cache.is_empty() {
        return true;
    }
    cache.iter().any(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))
}

// ---------- 调度 ----------
const DAY_MS: i64 = 24 * 3600 * 1000;
/// 明确积分不足/额度耗尽冷却（30 分钟）；每次积分刷新确认有效余额 > 0 即提前解除。
const QUOTA_EXHAUSTED_COOLDOWN_MS: i64 = 30 * 60_000;

static CREDIT_DELTA: Lazy<Mutex<HashMap<String, (i64, f64)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 按子 Key 允许的标签池过滤账号（纯函数便于单测）：
/// - Some(tags)（子 Key 指定标签池）：仅保留 poolTag 在 tags 内的账号；
/// - None（主 Key）：若 `exclude_desktop` 开启则排除 poolTag == "desktop" 的账号。
pub(crate) fn filter_pool_by_tags(
    accounts: Vec<Account>,
    allowed_pool_tags: &Option<Vec<String>>,
    exclude_desktop: bool,
) -> Vec<Account> {
    accounts
        .into_iter()
        .filter(|a| {
            let tag = if a.pool_tag.trim().is_empty() { "general" } else { a.pool_tag.as_str() };
            match allowed_pool_tags {
                Some(tags) => tags.iter().any(|t| t == tag),
                None => !(exclude_desktop && tag == "desktop"),
            }
        })
        .collect()
}

fn select_candidates(
    state: &Arc<AppState>,
    session_hash: &str,
    model: &str,
    key_ctx: &KeyContext,
) -> Vec<Account> {
    let ps = state.proxy_settings();
    let pool: Vec<Account> = state
        .accounts
        .enabled_accounts()
        .into_iter()
        .filter(|a| !a.auth_invalid && accounts::load_token(&a.uid).is_some())
        .collect();
    let tagged = filter_pool_by_tags(pool, &key_ctx.allowed_pool_tags, ps.exclude_desktop_accounts);
    if tagged.is_empty() {
        return Vec::new();
    }
    let mut enabled: Vec<Account> = tagged
        .iter()
        .filter(|a| !state.is_cooling(&a.uid) && !state.is_model_cooling(&a.uid, model))
        .cloned()
        .collect();
    if enabled.is_empty() {
        // 全在冷却：若还有未被账号级冷却（只是模型级冷却或全池 429）的账号，优先给非账号级冷却的一次机会。
        enabled = tagged.iter().filter(|a| !state.is_cooling(&a.uid)).cloned().collect();
    }
    if enabled.is_empty() {
        tracing::warn!("号池全部候选均处于冷却中，兜底放行一次以探测恢复");
        enabled = tagged;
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
            let mut v = enabled;
            v.sort_by(|a, b| remaining(a).partial_cmp(&remaining(b)).unwrap_or(Ordering::Equal));
            v
        }
        Strategy::Smart => {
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

    if ps.strategy != Strategy::ExpireFirst {
        promote_sticky(&mut ordered, sticky_uid.as_deref());
    }

    if let Some(top) = ordered.first() {
        tracing::info!(
            "选号：策略 {:?}，模型 {}，首选 {}（候选 {} 个，Key 范围 {:?}）",
            ps.strategy,
            model,
            top.nickname,
            ordered.len(),
            key_ctx.label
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
    tier: u8,
    next_expire: i64,
    expiring_remaining: f64,
    valid_remaining: f64,
}

fn expiry_rank(a: &Account, window_ms: i64, now_ms: i64, consumed_delta: f64) -> ExpiryRank {
    let Some(q) = &a.quota else {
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

/// 到期优先纯排序（pub(crate) 供 CLI 自动轮换复用同一套 FEFO 优先级）。
pub(crate) fn order_expire_first(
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
    if let Some(sid) = headers.get("x-session-id").and_then(|v| v.to_str().ok()).filter(|s| !s.is_empty()) {
        h.update(sid.as_bytes());
    } else if let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) {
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
        return;
    }
    if !ps.reasoning_effort.is_empty() && ps.reasoning_effort != "none" {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("reasoning_effort".into(), json!(ps.reasoning_effort));
        }
    }
}

// ---------- 转发 ----------
struct UpstreamOk {
    resp: reqwest::Response,
    permit: Option<OwnedSemaphorePermit>,
    acc_uid: String,
    model: String,
    started: i64,
    upstream_req: Value,
}

async fn forward_once(
    state: &Arc<AppState>,
    acc: &Account,
    req: Value,
    _is_stream: bool,
    session_hash: String,
    model: &str,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<UpstreamOk, String> {
    let mut tokens = accounts::load_token(&acc.uid).ok_or_else(|| "缺少 token".to_string())?;

    if should_refresh(&tokens) && !tokens.refresh_token.is_empty() {
        match state.api.refresh_token(&tokens).await {
            Ok(nt) => {
                let _ = accounts::store_token_guarded(&acc.uid, &nt);
                // 以保险库中最终留存的新 token 为准（若被代次保护拦截则沿用保险库中更新的那份）。
                tokens = accounts::load_token(&acc.uid).unwrap_or(nt);
            }
            Err(e) => {
                let msg = e.to_string();
                if is_refresh_invalid_error(&msg) {
                    let _ = state.accounts.set_auth_invalid(&acc.uid, true, &format!("refresh token 失效：{msg}"));
                    state.clear_cooling(&acc.uid);
                    tracing::warn!("账号 {} refresh token 已失效，标记 authInvalid 并停止选用（需重新授权）", acc.nickname);
                    return Err(format!("账号 {} 登录凭证已失效，请重新授权", acc.nickname));
                }
                tracing::warn!("刷新 token 失败({}): {msg}，尝试沿用现有 access token", acc.uid);
            }
        }
    }

    let url = format!("{}/v2/chat/completions", api_base(&tokens));
    let mut upstream_req = req.clone();
    if let Some(obj) = upstream_req.as_object_mut() {
        obj.insert("stream".into(), json!(true));
        let so = obj.entry("stream_options").or_insert_with(|| json!({}));
        if let Some(so_obj) = so.as_object_mut() {
            so_obj.insert("include_usage".into(), json!(true));
        }
    }

    let ps = state.proxy_settings();
    let session_uuid = state.accounts.get_or_init_session_uuid(&acc.uid);
    let started = Utc::now().timestamp_millis();
    let resp = state
        .api
        .post_chat_async(&url, &tokens, &upstream_req, &ps.client_version, &session_uuid)
        .await
        .map_err(|e| format!("网络错误: {e}"))?;

    let status = resp.status();
    let code = status.as_u16();

    if code == 401 {
        let txt = resp.text().await.unwrap_or_default();
        if is_refresh_invalid_error(&txt)
            || txt.contains("12153")
            || txt.to_lowercase().contains("token is invalid")
            || txt.to_lowercase().contains("invalid access token")
        {
            let _ = state.accounts.set_auth_invalid(&acc.uid, true, "上游 401：access/refresh token 已被判定失效");
            state.clear_cooling(&acc.uid);
            tracing::warn!("账号 {} 凭证被上游明确拒绝(401)，标记为需重新授权", acc.nickname);
            return Err(format!("账号 {} 凭证失效(401)，请重新授权", acc.nickname));
        }
        state.cool_down(&acc.uid, 10 * 60_000);
        tracing::warn!("账号 {} 鉴权失效(401)，冷却 10 分钟", acc.nickname);
        return Err(format!("账号 {} 鉴权失效(401)", acc.uid));
    }

    if !status.is_success() {
        let retry_after_ms = parse_retry_after_headers(resp.headers());
        let txt = resp.text().await.unwrap_or_default();
        let exhausted = is_quota_exhausted_text(&txt) || code == 402;
        if exhausted {
            state.cool_down_quota(&acc.uid, QUOTA_EXHAUSTED_COOLDOWN_MS);
            state.note_model_quota_cooldown(&acc.uid, model, QUOTA_EXHAUSTED_COOLDOWN_MS);
            tracing::warn!("账号 {} 积分不足，冷却 30 分钟（刷新出正余额提前解除）", acc.uid);
            return Err(format!("账号 {} 积分不足({code})", acc.uid));
        }
        if code == 429 {
            let base_ms = ps.rate_limit_base_sec.max(10) as i64 * 1000;
            let max_ms = ps.rate_limit_max_backoff_min.max(1) as i64 * 60_000;
            let ra = retry_after_ms.or_else(|| parse_retry_after_body(&txt));
            let dur = state.note_model_rate_limit(&acc.uid, model, ra, base_ms, max_ms);
            tracing::warn!(
                "账号 {} 模型 {} 触发 429 模型级限流冷却 {} 秒（不锁同账号其它模型）",
                acc.nickname,
                model,
                dur / 1000
            );
            return Err(format!("账号 {} 模型 {} 限流(429)", acc.nickname, model));
        }
        dump_chat_debug(&upstream_req, code, &txt);
        let head: String = txt.chars().take(200).collect();
        return Err(format!("上游 {code}: {head}"));
    }

    // 成功：解除该账号的账号级冷却与本模型的限流退避计数（保留其它模型独立的 429 冷却）。
    state.cooldown.lock().unwrap().remove(&acc.uid);
    state.quota_cooldown_uids.lock().unwrap().remove(&acc.uid);
    state.clear_model_rate_cooling(&acc.uid, model);
    let _ = state.accounts.touch_used(&acc.uid);
    state.set_sticky(&session_hash, &acc.uid, ps.sticky_ttl_min);

    Ok(UpstreamOk {
        resp,
        permit,
        acc_uid: acc.uid.clone(),
        model: model.to_string(),
        started,
        upstream_req,
    })
}

fn parse_retry_after_headers(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let v = headers.get("retry-after")?.to_str().ok()?.trim().to_string();
    if let Ok(sec) = v.parse::<u64>() {
        return Some(sec.min(86_400) as i64 * 1000);
    }
    None
}

fn parse_retry_after_body(txt: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(txt).ok()?;
    let find = |val: &Value| -> Option<f64> {
        val.get("retry_after").or_else(|| val.get("retryAfter")).and_then(|x| x.as_f64())
    };
    let n = find(&v).or_else(|| v.get("error").and_then(find))?;
    // 上游通常给秒数；数值大于 100000 时视为毫秒。
    let ms = if n > 100_000.0 { n as i64 } else { (n * 1000.0) as i64 };
    Some(ms.clamp(1000, 86_400_000))
}

async fn serve_upstream(
    state: &Arc<AppState>,
    up: UpstreamOk,
    model: String,
    mode: ResponseMode,
    key_ctx: KeyContext,
    headers: &HeaderMap,
) -> Response {
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bk = key_ctx.budget_key.clone();
    match mode {
        ResponseMode::OpenAiStream => stream_response(state, up, bk),
        ResponseMode::AnthropicStream => anthropic_stream_response(state, up, bk),
        ResponseMode::OpenAiJson => {
            let started = up.started;
            let acc_uid = up.acc_uid.clone();
            let req_dbg = up.upstream_req.clone();
            let permit = up.permit;
            match collect_openai_json(state, &acc_uid, &model, started, up.resp, ua, &req_dbg, bk).await {
                Ok(v) => {
                    drop(permit);
                    Json(v).into_response()
                }
                Err(e) => {
                    drop(permit);
                    err_resp(StatusCode::BAD_GATEWAY, &e)
                }
            }
        }
        ResponseMode::AnthropicJson => {
            let started = up.started;
            let acc_uid = up.acc_uid.clone();
            let req_dbg = up.upstream_req.clone();
            let permit = up.permit;
            match collect_openai_json(state, &acc_uid, &model, started, up.resp, ua, &req_dbg, bk).await {
                Ok(v) => {
                    drop(permit);
                    Json(anthropic::openai_json_to_anthropic(&v, &model)).into_response()
                }
                Err(e) => {
                    drop(permit);
                    proxy_err(true, StatusCode::BAD_GATEWAY, &e)
                }
            }
        }
    }
}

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

/// 把 OpenAI 流式 delta.tool_calls 的碎片合并进累加器（按 index 聚合 id/name/arguments）。
pub(crate) fn merge_tool_call_deltas(acc_list: &mut Vec<Value>, deltas: &Value) {
    let Some(arr) = deltas.as_array() else { return };
    for item in arr {
        let idx = item.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
        if idx >= 128 {
            continue;
        }
        while acc_list.len() <= idx {
            acc_list.push(json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}));
        }
        if let Some(id) = item.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            acc_list[idx]["id"] = json!(id);
        }
        if let Some(ty) = item.get("type").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            acc_list[idx]["type"] = json!(ty);
        }
        if let Some(func) = item.get("function") {
            if let Some(n) = func.get("name").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                let prev = acc_list[idx]["function"]["name"].as_str().unwrap_or("").to_string();
                // 重复下发完整 name 时避免拼接成两次：若新值等于已累加前缀则覆盖/保留
                if prev.is_empty() || !prev.ends_with(&n) && prev != n {
                    acc_list[idx]["function"]["name"] = json!(format!("{prev}{n}"));
                } else if prev != n {
                    acc_list[idx]["function"]["name"] = json!(n);
                }
            }
            if let Some(a) = func.get("arguments").and_then(|x| x.as_str()) {
                if !a.is_empty() {
                    let prev = acc_list[idx]["function"]["arguments"].as_str().unwrap_or("").to_string();
                    acc_list[idx]["function"]["arguments"] = json!(format!("{prev}{a}"));
                }
            }
        }
    }
}

async fn collect_openai_json(
    state: &Arc<AppState>,
    uid: &str,
    model: &str,
    started: i64,
    resp: reqwest::Response,
    ua: String,
    req: &Value,
    budget_key: Option<String>,
) -> Result<Value, String> {
    let mut bytes_stream = resp.bytes_stream();
    let mut content_buf = String::new();
    let mut reasoning_buf = String::new();
    let mut raw_tool_calls: Vec<Value> = Vec::new();
    let mut usage = json!({});
    let mut completion_id = String::new();
    let mut created: i64 = 0;
    let mut finish_reason = String::new();
    let mut text_pending = String::new();

    while let Some(chunk) = bytes_stream.next().await {
        let chunk = chunk.map_err(|e| format!("流读取错误: {e}"))?;
        text_pending.push_str(&String::from_utf8_lossy(&chunk));
        // 保留最后一个可能不完整的行
        let last_nl = text_pending.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let complete_part: String = text_pending.drain(..last_nl).collect();
        for line in complete_part.lines() {
            let payload = match line.trim().strip_prefix("data:") {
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
                if let Some(ch) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) {
                    if let Some(delta) = ch.get("delta") {
                        if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                            content_buf.push_str(c);
                        }
                        if let Some(rc) = delta.get("reasoning_content").and_then(|x| x.as_str()) {
                            reasoning_buf.push_str(rc);
                        }
                        if let Some(tcs) = delta.get("tool_calls") {
                            merge_tool_call_deltas(&mut raw_tool_calls, tcs);
                        }
                    }
                    if let Some(fr) = ch.get("finish_reason").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                        finish_reason = fr.to_string();
                    }
                }
            }
        }
    }

    let latency = Utc::now().timestamp_millis() - started;
    if finish_reason.contains("refusal") || finish_reason == "content_filter" || content_buf.is_empty() {
        dump_chat_debug(req, 200, &format!("finish_reason={finish_reason}\ncontent={content_buf}"));
    }
    log_usage_by_uid(state, uid, model, &usage, latency, 0, 200, true, &ua, budget_key.as_deref());

    let tool_calls: Vec<Value> = raw_tool_calls
        .into_iter()
        .filter(|t| !t["function"]["name"].as_str().unwrap_or("").is_empty() || !t["id"].as_str().unwrap_or("").is_empty())
        .collect();

    let mut message = json!({"role": "assistant", "content": content_buf});
    if !reasoning_buf.is_empty() {
        message.as_object_mut().unwrap().insert("reasoning_content".into(), json!(reasoning_buf));
    }
    if !tool_calls.is_empty() {
        message.as_object_mut().unwrap().insert("tool_calls".into(), json!(tool_calls));
        if message["content"] == json!("") {
            message.as_object_mut().unwrap().insert("content".into(), Value::Null);
        }
    }

    Ok(json!({
        "id": if completion_id.is_empty() { format!("cmpl-{}", Utc::now().timestamp_millis()) } else { completion_id },
        "object": "chat.completion",
        "created": if created > 0 { created } else { Utc::now().timestamp() },
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": if finish_reason.is_empty() { "stop".to_string() } else { finish_reason }}],
        "usage": usage,
    }))
}

fn sse_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers
}

fn stream_response(
    state: &Arc<AppState>,
    up: UpstreamOk,
    budget_key: Option<String>,
) -> Response {
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let state2 = state.clone();
    let model2 = up.model.clone();
    let acc_uid = up.acc_uid.clone();
    let started = up.started;
    let permit = up.permit;
    let upstream_req = up.upstream_req.clone();
    let resp = up.resp;

    tokio::spawn(async move {
        // permit 绑定在本后台任务生命周期内：流结束（或客户端断开）才释放并发槽。
        let _permit = permit;
        let mut bytes_stream = resp.bytes_stream();
        let mut usage = json!({});
        let mut ttft: i64 = 0;
        let mut first = true;
        let mut upstream_err = false;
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
                        break;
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
        let text = String::from_utf8_lossy(&raw).to_string();
        if upstream_err
            || text.contains("REFUSAL")
            || text.contains("refusal")
            || text.contains("content_filter")
            || text.contains("\"error\"")
        {
            dump_chat_debug(&upstream_req, status as u16, &text);
        }
        log_usage_by_uid(&state2, &acc_uid, &model2, &usage, latency, ttft, status, ok, "", budget_key.as_deref());
    });

    sse_body_response(ReceiverStream::new(rx))
}

fn anthropic_stream_response(
    state: &Arc<AppState>,
    up: UpstreamOk,
    budget_key: Option<String>,
) -> Response {
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);
    let state2 = state.clone();
    let model2 = up.model.clone();
    let acc_uid = up.acc_uid.clone();
    let started = up.started;
    let permit = up.permit;
    let resp = up.resp;

    tokio::spawn(async move {
        let _permit = permit;
        let mut bytes_stream = resp.bytes_stream();
        let mut tr = anthropic::AnthropicSseTransformer::new();
        let mut last_usage = json!({});
        let mut ttft: i64 = 0;
        let mut first = true;

        while let Some(chunk) = bytes_stream.next().await {
            let Ok(c) = chunk else { break };
            if first && !c.is_empty() {
                ttft = Utc::now().timestamp_millis() - started;
                first = false;
            }
            scan_usage(&c, &mut last_usage);
            let out = tr.feed(&c);
            if !out.is_empty() && tx.send(Ok(Bytes::from(out))).await.is_err() {
                return; // 客户端断开：直接退出并释放 _permit
            }
        }
        let tail = tr.finish();
        if !tail.is_empty() {
            let _ = tx.send(Ok(Bytes::from(tail))).await;
        }
        let latency = Utc::now().timestamp_millis() - started;
        log_usage_by_uid(&state2, &acc_uid, &model2, &last_usage, latency, ttft, 200, true, "", budget_key.as_deref());
    });

    sse_body_response(ReceiverStream::new(rx))
}

fn sse_body_response<S>(s: S) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let body = Body::from_stream(s);
    (sse_headers(), body).into_response()
}

fn scan_usage(chunk: &Bytes, usage: &mut Value) {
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
    budget_key: Option<&str>,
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
    let credits = usage
        .get("credit")
        .and_then(|c| c.as_f64())
        .unwrap_or_else(|| total as f64 / 1000.0);
    if credits > 0.0 {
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
    record_key_credit(budget_key, credits);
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

fn dump_chat_debug(req: &Value, status: u16, resp_text: &str) {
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

fn proxy_err(anthropic_fmt: bool, code: StatusCode, msg: &str) -> Response {
    if anthropic_fmt {
        (code, Json(json!({"type": "error", "error": {"type": "api_error", "message": msg}}))).into_response()
    } else {
        err_resp(code, msg)
    }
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
    use crate::state::{ProxyApiKey, ProxySettings};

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

    #[test]
    fn 附加子_key_重复或过短拒绝启动() {
        let mut p = ps("127.0.0.1", "0123456789abcdef", 8765);
        p.extra_api_keys.push(ProxyApiKey { key: "short".into(), ..Default::default() });
        assert!(preflight(&p).is_err());
        p.extra_api_keys[0].key = "fedcba9876543210".into();
        assert!(preflight(&p).is_ok());
        p.extra_api_keys.push(ProxyApiKey { key: "0123456789abcdef".into(), ..Default::default() });
        assert!(preflight(&p).is_err(), "与主 Key 相同必须拒绝");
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
            pool_tag: "general".into(),
            auth_invalid: false,
            auth_invalid_reason: String::new(),
            session_uuid: String::new(),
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
        let stale = acc("stale_expired", vec![res(999.0, Some(now - 60_000))]);
        let long = acc("long_ok", vec![res(200.0, None)]);
        let exp = acc("expiring", vec![res(10.0, Some(now + 2 * DAY_MS))]);
        assert_eq!(stale.quota.as_ref().unwrap().valid_remaining_at(now), 0.0);
        let out = order_expire_first(vec![stale.clone(), long.clone(), exp.clone()], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out), vec!["expiring", "long_ok", "stale_expired"]);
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
        assert_eq!(uids(&out7), vec!["long", "d8"]);
        let out10 = order_expire_first(vec![d8, long], 10, now, &HashMap::new(), None);
        assert_eq!(uids(&out10), vec!["d8", "long"]);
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
        let exp_at = now + 2 * 3600_000;
        let a = acc("a200", vec![res(200.0, Some(exp_at))]);
        let b = acc("b150", vec![res(150.0, Some(exp_at))]);
        let c = acc("c_small", vec![res(30.0, None)]);
        let out0 = order_expire_first(vec![b.clone(), a.clone()], 7, now, &HashMap::new(), None);
        assert_eq!(uids(&out0), vec!["a200", "b150"]);
        let mut used = HashMap::new();
        used.insert("a200".to_string(), 100.0);
        let out1 = order_expire_first(vec![b, a], 7, now, &used, None);
        assert_eq!(uids(&out1), vec!["b150", "a200"]);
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
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("tmr_20"));
        assert_eq!(uids(&out), vec!["tmr_20", "tmr_8", "d2", "long"]);
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("d2"));
        assert_eq!(uids(&out), vec!["tmr_8", "tmr_20", "d2", "long"]);
        let out = order_expire_first(input.clone(), 7, now, &HashMap::new(), Some("long"));
        assert_eq!(uids(&out), vec!["tmr_8", "tmr_20", "d2", "long"]);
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
        let mut sorted = vec![b, c, a];
        promote_sticky(&mut sorted, Some("a"));
        assert_eq!(uids(&sorted), vec!["a", "b", "c"]);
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
    fn 策略枚举序列化与配置缺省兼容() {
        assert_eq!(serde_json::to_value(Strategy::ExpireFirst).unwrap(), serde_json::json!("expire-first"));
        let ps: ProxySettings = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(ps.expiring_window_days, 7);
        assert_eq!(ps.strategy, Strategy::Smart);
        assert_eq!(ps.max_concurrency_per_account, 2, "默认单账号并发上限 2");
        assert_eq!(ps.client_version, "5.12.3");
        assert!(!ps.exclude_desktop_accounts);
    }

    #[test]
    fn 模型映射与场景路由优先级正确() {
        let mut ps = ProxySettings {
            default_model: "m-default".into(),
            model_map: HashMap::from([("claude-sonnet-4-5".to_string(), "glm-mapped".to_string())]),
            route_think_model: "m-think".into(),
            route_long_context_model: "m-long".into(),
            route_long_context_tokens: 1000,
            route_light_model: "m-light".into(),
            route_light_max_chars: 200,
            ..Default::default()
        };
        // 普通映射
        let r = json!({"model": "claude-sonnet-4-5", "messages": [{"role":"user","content":"写一篇文章：".to_owned() + &"长".repeat(600)}]});
        assert_eq!(apply_model_map_and_router(&r, &ps), ("glm-mapped".to_string(), true));
        // 轻量路由覆盖普通映射
        let light = json!({"model": "claude-sonnet-4-5", "messages": [{"role":"user","content":"你好"}]});
        assert_eq!(apply_model_map_and_router(&light, &ps), ("m-light".to_string(), true));
        // 带工具不视为轻量
        let with_tool = json!({"model": "claude-sonnet-4-5", "tools": [{"type":"function","function":{"name":"f"}}], "messages": [{"role":"user","content":"hi"}]});
        assert_eq!(apply_model_map_and_router(&with_tool, &ps), ("glm-mapped".to_string(), true));
        // 长上下文优先于轻量（长文本本身超过轻量上限，走长上下文）
        let long = json!({"model": "claude-sonnet-4-5", "messages": [{"role":"user","content":"字".repeat(5000)}]});
        assert_eq!(apply_model_map_and_router(&long, &ps), ("m-long".to_string(), true));
        // 思考模型优先于长上下文
        let think = json!({"model": "m", "reasoning_effort": "high", "messages": [{"role":"user","content":"字".repeat(5000)}]});
        assert_eq!(apply_model_map_and_router(&think, &ps), ("m-think".to_string(), true));
        ps.reasoning_effort = "none".into();
        ps.route_light_model = String::new();
        // reasoning_effort=none 不触发思考路由，轻量路由关闭后回落原模型
        let none_eff = json!({"model": "m", "reasoning_effort": "none", "messages": [{"role":"user","content":"hi"}]});
        assert_eq!(apply_model_map_and_router(&none_eff, &ps), ("m".to_string(), false));
    }

    #[test]
    fn 子_key_标签池与桌面端避让过滤() {
        let mut g = acc("g", vec![]);
        g.pool_tag = "general".into();
        let mut p = acc("p", vec![]);
        p.pool_tag = "proxy".into();
        let mut d = acc("d", vec![]);
        d.pool_tag = "desktop".into();
        let all = vec![g.clone(), p.clone(), d.clone()];
        assert_eq!(uids(&filter_pool_by_tags(all.clone(), &None, false)), vec!["g", "p", "d"]);
        assert_eq!(uids(&filter_pool_by_tags(all.clone(), &None, true)), vec!["g", "p"]);
        assert_eq!(uids(&filter_pool_by_tags(all.clone(), &Some(vec!["proxy".into()]), false)), vec!["p"]);
    }

    #[test]
    fn retry_after_头与体解析() {
        let mut hm = reqwest::header::HeaderMap::new();
        hm.insert("retry-after", "45".parse().unwrap());
        assert_eq!(parse_retry_after_headers(&hm), Some(45_000));
        assert_eq!(parse_retry_after_body("{\"error\":{\"retry_after\":12}}"), Some(12_000));
        assert_eq!(parse_retry_after_body("not json"), None);
    }

    #[test]
    fn 流式工具碎片合并还原完整调用() {
        let mut acc_list = Vec::new();
        merge_tool_call_deltas(&mut acc_list, &json!([
            {"index": 0, "id": "call_1", "type": "function", "function": {"name": "run_", "arguments": "{\"cmd\":"}}
        ]));
        merge_tool_call_deltas(&mut acc_list, &json!([
            {"index": 0, "function": {"name": "sh", "arguments": "\"ls\"}"}},
            {"index": 1, "id": "call_2", "type": "function", "function": {"name": "f2", "arguments": "{}"}}
        ]));
        assert_eq!(acc_list.len(), 2);
        assert_eq!(acc_list[0]["id"], "call_1");
        assert_eq!(acc_list[0]["function"]["name"], "run_sh");
        let args: Value = serde_json::from_str(acc_list[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["cmd"], "ls");
        assert_eq!(acc_list[1]["id"], "call_2");
    }
}
