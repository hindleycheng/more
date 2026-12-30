//! 定时任务：周期性刷新积分 + 每日自动签到 + 猫猫旅行自动托管。同时暴露给命令层手动触发。

use std::sync::Arc;

use chrono::{DateTime, Local, Timelike, Utc};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use tokio_cron_scheduler::{Job, JobScheduler};

use crate::accounts::{self, QuotaSnapshot};
use crate::api::should_refresh;
use crate::error::WmResult;
use crate::state::AppState;

/// 单个账号刷新结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshResult {
    pub uid: String,
    pub nickname: String,
    pub ok: bool,
    pub quota: Option<QuotaSnapshot>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckinResult {
    pub uid: String,
    pub nickname: String,
    pub ok: bool,
    pub reward: f64,
    pub already: bool,
    pub streak: i64,
    pub message: String,
}

/// 刷新所有（或指定）账号的积分余额。
pub async fn refresh_quota(state: Arc<AppState>, uids: Option<Vec<String>>) -> Vec<RefreshResult> {
    let accounts = state.accounts.all();
    let mut out = Vec::new();
    for acc in accounts {
        if let Some(list) = &uids {
            if !list.contains(&acc.uid) {
                continue;
            }
        } else if acc.auth_invalid {
            // 后台自动刷新跳过已标记掉号的账号（手动指定 uids 刷新时仍允许尝试以确认状态）。
            continue;
        }
        let tokens = match accounts::load_token(&acc.uid) {
            Some(t) => t,
            None => {
                out.push(RefreshResult {
                    uid: acc.uid,
                    nickname: acc.nickname,
                    ok: false,
                    quota: None,
                    error: Some("无本地凭证，需重新授权".into()),
                });
                continue;
            }
        };
        // 过期先刷新
        let tokens = if should_refresh(&tokens) && !tokens.refresh_token.is_empty() {
            match state.api.refresh_token(&tokens).await {
                Ok(nt) => {
                    let _ = accounts::store_token_guarded(&acc.uid, &nt);
                    accounts::load_token(&acc.uid).unwrap_or(nt)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if crate::api::is_refresh_invalid_error(&msg) {
                        let _ = state.accounts.set_auth_invalid(&acc.uid, true, &format!("refresh token 失效：{msg}"));
                        tracing::warn!("账号 {} refresh token 已失效，标记掉号并停止继续请求", acc.nickname);
                        out.push(RefreshResult {
                            uid: acc.uid,
                            nickname: acc.nickname,
                            ok: false,
                            quota: None,
                            error: Some("登录凭证已失效（refresh token 无效），请到猫口名册重新授权".into()),
                        });
                        continue;
                    }
                    tracing::warn!("刷新 token 失败({}): {msg}，继续尝试用现有 token 查询", acc.nickname);
                    tokens
                }
            }
        } else {
            tokens
        };
        let mut q_res = state.api.fetch_quota(&tokens).await;
        // access token 被其它客户端刷新顶失效时，强制 refresh 一次并重试一次
        let mut refresh_failed_invalid = false;
        if let Err(e) = &q_res {
            if e.to_string().contains("401") && !tokens.refresh_token.is_empty() {
                match state.api.refresh_token(&tokens).await {
                    Ok(nt) => {
                        let _ = accounts::store_token_guarded(&acc.uid, &nt);
                        if let Some(fresh) = accounts::load_token(&acc.uid).or(Some(nt)) {
                            q_res = state.api.fetch_quota(&fresh).await;
                        }
                    }
                    Err(re) => {
                        let rmsg = re.to_string();
                        if crate::api::is_refresh_invalid_error(&rmsg) || rmsg.contains("401") {
                            refresh_failed_invalid = true;
                        }
                    }
                }
            }
        }
        match q_res {
            Ok(mut q) => {
                if let Ok(st) = state.api.fetch_status(&tokens).await {
                    let plan = st
                        .get("data")
                        .and_then(|d| d.get("planTierName").or(d.get("plan")))
                        .and_then(|p| p.as_str())
                        .unwrap_or("")
                        .to_string();
                    q.plan = plan;
                }
                let _ = state.accounts.update_quota(&acc.uid, q.clone());
                state.record_balance(&acc.uid, q.remaining);
                if q.valid_remaining_at(Utc::now().timestamp_millis()) > 0.0 {
                    state.clear_quota_cooling(&acc.uid);
                }
                out.push(RefreshResult { uid: acc.uid, nickname: acc.nickname, ok: true, quota: Some(q), error: None });
            }
            Err(e) => {
                let clean_err = e.to_string().replace("上游错误: 上游错误:", "上游错误:");
                if clean_err.contains("401") && (refresh_failed_invalid || accounts::load_token(&acc.uid).map(|t| t.refresh_token.is_empty()).unwrap_or(true)) {
                    let _ = state.accounts.set_auth_invalid(&acc.uid, true, "积分查询 401 且 token 刷新未通过（凭证已被吊销/互顶失效）");
                    out.push(RefreshResult {
                        uid: acc.uid,
                        nickname: acc.nickname,
                        ok: false,
                        quota: None,
                        error: Some("登录凭证已失效，请到猫口名册点击「重新网页授权」".into()),
                    });
                    continue;
                }
                tracing::warn!("刷新积分失败({}): {clean_err}", acc.nickname);
                out.push(RefreshResult {
                    uid: acc.uid,
                    nickname: acc.nickname,
                    ok: false,
                    quota: None,
                    error: Some(clean_err),
                })
            }
        }
    }
    out
}

/// 对全部启用账号执行签到。
pub async fn checkin_all(state: Arc<AppState>) -> Vec<CheckinResult> {
    let accounts = state.accounts.enabled_accounts();
    let mut out = Vec::new();
    for acc in accounts {
        out.push(checkin_one(state.clone(), &acc.uid).await);
    }
    out
}

pub async fn checkin_one(state: Arc<AppState>, uid: &str) -> CheckinResult {
    let nickname = state.accounts.get(uid).map(|a| a.nickname).unwrap_or_default();
    if state.accounts.get(uid).map(|a| a.auth_invalid).unwrap_or(false) {
        return CheckinResult {
            uid: uid.to_string(),
            nickname,
            ok: false,
            reward: 0.0,
            already: false,
            streak: 0,
            message: "登录凭证已失效，请先重新网页授权".into(),
        };
    }
    let tokens = match accounts::load_token(uid) {
        Some(t) => t,
        None => {
            return CheckinResult {
                uid: uid.to_string(),
                nickname,
                ok: false,
                reward: 0.0,
                already: false,
                streak: 0,
                message: "无本地凭证，需重新授权".into(),
            }
        }
    };
    let tokens = if should_refresh(&tokens) && !tokens.refresh_token.is_empty() {
        match state.api.refresh_token(&tokens).await {
            Ok(nt) => {
                let _ = accounts::store_token_guarded(uid, &nt);
                nt
            }
            Err(_) => tokens,
        }
    } else {
        tokens
    };

    // 先查状态，避免重复
    let (checked, streak, _) = state.api.fetch_checkin_status(&tokens).await.unwrap_or((false, 0, serde_json::Value::Null));
    if checked {
        let _ = state.accounts.update_checkin(uid, true, streak);
        // 今日已由官方侧签到：仍写台账，日历才会显示为已打卡
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        crate::history::record_checkin(uid, &today, true, 0.0, streak);
        return CheckinResult { uid: uid.to_string(), nickname, ok: true, reward: 0.0, already: true, streak, message: "今日已签到".into() };
    }

    // 签到前余额快照：签到成功响应体未必含“到账积分”字段（WorkBuddy 不用通用键名），
    // 故用签到前后余额差反推本次实际到账，比解析响应字段更可靠。
    let before = state.api.fetch_quota(&tokens).await.ok().map(|q| q.remaining);

    match state.api.do_checkin(&tokens).await {
        Ok((ok, reward, raw)) => {
            // 检测"已签到"（code 10001 或消息含"已签到"）
            let already_in_raw = raw.get("code").and_then(|c| c.as_i64()) == Some(10001)
                || raw.get("msg").and_then(|m| m.as_str()).map(|s| s.contains("已签到")).unwrap_or(false);
            if already_in_raw {
                let _ = state.accounts.update_checkin(uid, true, streak);
                // 今日已由官方侧签到：仍写台账，日历才会显示为已打卡
                let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                crate::history::record_checkin(uid, &today, true, 0.0, streak);
        return CheckinResult { uid: uid.to_string(), nickname, ok: true, reward: 0.0, already: true, streak, message: "今日已签到".into() };
            }
            if ok {
                let _ = state.accounts.update_checkin(uid, true, streak + 1);
            }
            // 反推本次到账：优先用余额差（>0.5 才认，滤掉浮点噪声），否则回落响应解析值。
            let mut gained = reward;
            if ok {
                if let Some(nq) = state.api.fetch_quota(&tokens).await.ok() {
                    let _ = state.accounts.update_quota(uid, nq.clone());
                    state.record_balance(uid, nq.remaining);
                    if let Some(b) = before {
                        let d = nq.remaining - b;
                        if d > 0.5 {
                            gained = d;
                        }
                    }
                }
            }
            let gained = (gained * 100.0).round() / 100.0;
            if ok {
                let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                crate::history::record_checkin(uid, &today, true, gained, streak + 1);
            }
            CheckinResult {
                uid: uid.to_string(),
                nickname,
                ok,
                reward: gained,
                already: false,
                streak: streak + if ok { 1 } else { 0 },
                message: if ok { format!("签到成功 +{gained}") } else { "签到失败".into() },
            }
        }
        Err(e) => CheckinResult {
            uid: uid.to_string(),
            nickname,
            ok: false,
            reward: 0.0,
            already: false,
            streak,
            message: e.to_string(),
        },
    }
}

/// 启动调度器：每 10 分钟刷新积分；每日到点自动签到；每 5 分钟旅行托管。
pub async fn start(app: AppHandle, state: Arc<AppState>) -> WmResult<JobScheduler> {
    let sched = JobScheduler::new().await?;

    // 积分刷新：启动时立即刷一次（避免首 10 分钟用旧快照路由），之后每 10 分钟刷新。
    {
        let st = state.clone();
        let handle = app.clone();
        let job = Job::new_async("0 0/10 * * * *", move |_uuid, _l| {
            let st = st.clone();
            let handle = handle.clone();
            Box::pin(async move {
                let results = refresh_quota(st, None).await;
                let _ = handle.emit("quota-refreshed", &results);
            })
        })?;
        sched.add(job).await?;

        let st_init = state.clone();
        let handle_init = app.clone();
        tokio::spawn(async move {
            let results = refresh_quota(st_init, None).await;
            tracing::info!("启动即刷新积分完成：{}/{} 成功", results.iter().filter(|r| r.ok).count(), results.len());
            let _ = handle_init.emit("quota-refreshed", &results);
        });
    }

    // 自动签到：每分钟 tick 一次；到点（或已过点且今日未跑过）触发一次批量签到。
    // 改为"到点后首个 tick 触发 + 当日去重"：即使 App 未在设定时刻正好开着，之后打开也会补签当天这次；同日不重复。
    {
        let st = state.clone();
        let job = Job::new_async("0 * * * * *", move |_uuid, _l| {
            let st = st.clone();
            Box::pin(async move {
                let (enabled, hour, min) = {
                    let s = st.settings.read().unwrap();
                    let (h, m) = parse_hm(&s.checkin.daily_time);
                    (s.checkin.auto_enabled, h, m)
                };
                if !enabled {
                    return;
                }
                let now = Local::now();
                // 用"当日分钟数"比较：当前时刻 >= 目标时刻才算到点（含已过点的补签）。
                if now.hour() * 60 + now.minute() < hour * 60 + min {
                    return;
                }
                let today = now.format("%Y-%m-%d").to_string();
                {
                    let mut done = st.auto_checkin_done_date.lock().unwrap();
                    if *done == today {
                        return; // 今日已跑过，去重
                    }
                    *done = today.clone();
                }
                let results = checkin_all(st.clone()).await;
                let any = results.iter().any(|r| r.ok && !r.already);
                if any {
                    let _ = refresh_quota(st.clone(), None).await;
                }
                // 落一份调度标记，便于真机确认"到点是否触发"及结果概览。
                let summary: Vec<_> = results
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "uid": r.uid,
                            "nickname": r.nickname,
                            "ok": r.ok,
                            "already": r.already,
                            "reward": r.reward,
                            "streak": r.streak,
                        })
                    })
                    .collect();
                let marker = serde_json::json!({
                    "fired_at_local": now.format("%Y-%m-%d %H:%M:%S").to_string(),
                    "target_time": format!("{:02}:{:02}", hour, min),
                    "checked_in_now": any,
                    "results": summary,
                });
                crate::debug::dump("checkin-scheduler-debug.json", &marker);
            })
        })?;
        sched.add(job).await?;
    }

    // 猫猫旅行自动托管：每 60 分钟（一天只派一次猫，5 分钟太频繁易触发官方风控）。
    {
        let st = state.clone();
        let handle = app.clone();
        let job = Job::new_async("0 0 * * * *", move |_uuid, _l| {
            let st = st.clone();
            let handle = handle.clone();
            Box::pin(async move {
                travel_tick(handle, st).await;
            })
        })?;
        sched.add(job).await?;
    }

    // 每日 Token 保活：每分钟 tick，到点（或已过点且今日未跑过）主动刷新一次 refresh_token（不消耗积分）。
    {
        static KEEPALIVE_DONE: once_cell::sync::Lazy<std::sync::Mutex<String>> =
            once_cell::sync::Lazy::new(|| std::sync::Mutex::new(String::new()));
        let st = state.clone();
        let job = Job::new_async("0 * * * * *", move |_uuid, _l| {
            let st = st.clone();
            Box::pin(async move {
                let (enabled, hour, min) = {
                    let s = st.settings.read().unwrap();
                    let (h, m) = parse_hm(&s.token_keepalive_time);
                    (s.token_keepalive_enabled, h, m)
                };
                if !enabled {
                    return;
                }
                let now = Local::now();
                if now.hour() * 60 + now.minute() < hour * 60 + min {
                    return;
                }
                let today = now.format("%Y-%m-%d").to_string();
                {
                    let mut done = KEEPALIVE_DONE.lock().unwrap();
                    if *done == today {
                        return;
                    }
                    *done = today;
                }
                let res = keepalive_tokens(st).await;
                tracing::info!("每日 Token 保活完成：{}/{} 成功", res.iter().filter(|r| r.ok).count(), res.len());
            })
        })?;
        sched.add(job).await?;
    }

    // 已达成奖励自动领取：默认关闭；开启后每天执行一次（仅领官方标记 completed 的任务、可兑换档位与已到站旅行）。
    {
        static REWARD_CLAIM_DONE: once_cell::sync::Lazy<std::sync::Mutex<String>> =
            once_cell::sync::Lazy::new(|| std::sync::Mutex::new(String::new()));
        let st = state.clone();
        let handle = app.clone();
        let job = Job::new_async("0 * * * * *", move |_uuid, _l| {
            let st = st.clone();
            let handle = handle.clone();
            Box::pin(async move {
                if !st.settings.read().unwrap().reward_auto_claim_enabled {
                    return;
                }
                let today = Local::now().format("%Y-%m-%d").to_string();
                {
                    let mut done = REWARD_CLAIM_DONE.lock().unwrap();
                    if *done == today {
                        return;
                    }
                    *done = today;
                }
                let res = claim_available_rewards(st.clone(), None).await;
                let claimed: u32 = res.iter().map(|r| r.claimed_count).sum();
                if claimed > 0 {
                    let _ = refresh_quota(st.clone(), None).await;
                    let _ = handle.emit("rewards-claimed", &res);
                }
            })
        })?;
        sched.add(job).await?;
    }

    // CodeBuddy CLI 后续会话默认账号自动轮换：每分钟检查间隔，仅更新配置文件，不碰正在运行的会话。
    {
        let st = state.clone();
        let handle = app.clone();
        let job = Job::new_async("30 * * * * *", move |_uuid, _l| {
            let st = st.clone();
            let handle = handle.clone();
            Box::pin(async move {
                if !st.settings.read().unwrap().cli_rotate_enabled {
                    return;
                }
                match crate::cli_switch::rotate_best_account(&st, false).await {
                    Ok(v) => {
                        if v.get("rotated").and_then(|x| x.as_bool()).unwrap_or(false) {
                            let _ = handle.emit("cli-rotated", &v);
                        }
                    }
                    Err(e) => tracing::warn!("CLI 自动轮换跳过：{e}"),
                }
            })
        })?;
        sched.add(job).await?;
    }

    sched.start().await?;
    Ok(sched)
}

fn parse_hm(s: &str) -> (u32, u32) {
    let mut it = s.split(':');
    let h = it.next().and_then(|v| v.parse().ok()).unwrap_or(9u32);
    let m = it.next().and_then(|v| v.parse().ok()).unwrap_or(0u32);
    (h, m)
}

/// 猫猫旅行自动托管 tick（每 60 分钟一次）：
/// - arrived → 自动领取 + 通知
/// - idle + auto_enabled → 自动派猫（按策略选地点）
/// - traveling → 记录到 seen_traveling（用于区分在线到点 vs 离线到点）
/// 当日熔断：连续 3 次确认“所有账号都 idle+今日已达上限”后，将今日标记为完成，
/// 之后当日不再调用任何官方接口（避免高频轮询触发账号风控）；次日自动恢复。
async fn travel_tick(app: AppHandle, state: Arc<AppState>) {
    let today = Local::now().format("%Y-%m-%d").to_string();
    // 熔断早退：今日已确认全部账号达上限，直接返回，不发起任何官方请求。
    if *state.travel_done_date.lock().unwrap() == today {
        let marker = serde_json::json!({
            "fired_at_local": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "skipped": "daily_circuit_breaker（今日已达上限，不再轮询官方接口）",
        });
        crate::debug::dump("travel-scheduler-debug.json", &marker);
        return;
    }

    let auto_enabled = state.settings.read().unwrap().travel.auto_enabled;
    let policy = state.settings.read().unwrap().travel.location_policy.clone();
    let mut actions: Vec<serde_json::Value> = Vec::new();
    // 本轮是否“所有已查账号都今日完工”（idle+达上限）；任何 traveling/arrived/可派发/查询失败都会置 false。
    let mut all_done = true;
    let mut any_queried = false;

    let enabled = state.accounts.enabled_accounts();
    // 拿一个 token 获取地点配置（缓存一次即可）
    let tokens_first = enabled.iter().find_map(|a| accounts::load_token(&a.uid));
    let locations = match &tokens_first {
        Some(t) => state.api.buddy_travel_config(t).await.unwrap_or_default(),
        None => return,
    };

    for acc in &enabled {
        let Some(tokens) = accounts::load_token(&acc.uid) else {
            continue;
        };
        any_queried = true;
        let status = match state.api.buddy_travel_status(&tokens).await {
            Ok(s) => s,
            Err(e) => {
                all_done = false; // 查询失败不能当作完工，保留下一轮重试
                actions.push(serde_json::json!({"uid": acc.uid, "action": "status_failed", "error": e.to_string()}));
                continue;
            }
        };

        match status.state.as_str() {
            "arrived" => {
                all_done = false;
                // 自动领取
                match state.api.buddy_travel_claim(&tokens).await {
                    Ok(_) => {
                        actions.push(serde_json::json!({"uid": acc.uid, "action": "claimed"}));
                        let _ = app.emit("travel-claimed", serde_json::json!({
                            "uid": acc.uid,
                            "nickname": acc.nickname,
                        }));
                        let _ = app.notification().builder()
                            .title("猫猫旅行")
                            .body(format!("{}的猫猫旅行已结束，奖励已自动领取", acc.nickname))
                            .show();
                    }
                    Err(e) => {
                        actions.push(serde_json::json!({"uid": acc.uid, "action": "claim_failed", "error": e.to_string()}));
                        tracing::warn!("旅行领取失败({}): {e}", acc.uid);
                    }
                }
            }
            "traveling" => {
                all_done = false;
                // 记录本会话看到过旅行中
                state.travel_seen_traveling.lock().unwrap().insert(acc.uid.clone());
                actions.push(serde_json::json!({"uid": acc.uid, "action": "none", "state": "traveling"}));
            }
            "idle" if auto_enabled && !locations.is_empty() => {
                if status.daily_limit_reached {
                    // 服务端判定今日旅行次数已用完：此账号今日完工（保持 all_done 不变）。
                    actions.push(serde_json::json!({"uid": acc.uid, "action": "skip_daily_limit"}));
                    let _ = app.emit("travel-skip-limit", serde_json::json!({
                        "uid": acc.uid,
                        "nickname": acc.nickname,
                    }));
                } else {
                    // 还能派猫 → 今日未完工；自动派猫
                    all_done = false;
                    let loc = select_location(&locations, &policy, &acc.uid, &state);
                    if let Some(loc) = loc {
                        let dep = state.api.buddy_travel_depart(&tokens, loc.id).await;
                        match dep {
                            Ok(_) => {
                                actions.push(serde_json::json!({"uid": acc.uid, "action": "departed", "location": loc.name}));
                                state.travel_seen_traveling.lock().unwrap().insert(acc.uid.clone());
                                let _ = app.emit("travel-departed", serde_json::json!({
                                    "uid": acc.uid,
                                    "nickname": acc.nickname,
                                    "location": loc.name,
                                }));
                            }
                            Err(e) => {
                                actions.push(serde_json::json!({"uid": acc.uid, "action": "depart_failed", "error": e.to_string()}));
                                tracing::warn!("自动派猫失败({}): {e}", acc.uid);
                            }
                        }
                    }
                }
            }
            other => {
                all_done = false;
                actions.push(serde_json::json!({"uid": acc.uid, "action": "none", "state": other}));
            }
        }
    }

    // 熔断计数：本轮若所有已查账号都完工，连累加；连续达 3 次则今日熍断（防单次偶发误判）。
    let streak_now = {
        let mut streak = state.travel_limit_streak.lock().unwrap();
        if any_queried && all_done {
            *streak += 1;
        } else {
            *streak = 0;
        }
        *streak
    };
    if any_queried && all_done && streak_now >= 3 {
        *state.travel_done_date.lock().unwrap() = today.clone();
        actions.push(serde_json::json!({"action": "circuit_breaker_tripped", "date": today}));
    }

    // 落一份巡检标记（同 checkin-scheduler-debug 的思路）：真机排查“为什么没自动出发”直接看它。
    let marker = serde_json::json!({
        "fired_at_local": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "auto_enabled": auto_enabled,
        "policy": policy,
        "locations": locations.len(),
        "all_done": any_queried && all_done,
        "limit_streak": streak_now,
        "done_today": *state.travel_done_date.lock().unwrap(),
        "actions": actions,
    });
    crate::debug::dump("travel-scheduler-debug.json", &marker);
}

/// 根据策略选择旅行地点。
fn select_location(
    locations: &[crate::api::TravelLocation],
    policy: &str,
    uid: &str,
    state: &Arc<AppState>,
) -> Option<crate::api::TravelLocation> {
    if locations.is_empty() {
        return None;
    }
    match policy {
        "shortest" => locations.iter().min_by(|a, b| {
            a.duration_max_hours.partial_cmp(&b.duration_max_hours).unwrap_or(std::cmp::Ordering::Equal)
        }),
        "rotate" => {
            let mut rotate = state.travel_rotate.lock().unwrap();
            let idx = rotate.entry(uid.to_string()).or_insert(0);
            let loc = locations.get(*idx % locations.len());
            *idx = idx.wrapping_add(1);
            loc
        }
        _ => {
            // longest (default)
            locations.iter().max_by(|a, b| {
                a.duration_max_hours.partial_cmp(&b.duration_max_hours).unwrap_or(std::cmp::Ordering::Equal)
            })
        }
    }
    .cloned()
}

/// 计算距下次刷新的秒数（前端展示用）。
pub fn next_refresh_in(last: Option<DateTime<Utc>>) -> i64 {
    match last {
        Some(t) => {
            let elapsed = Utc::now().signed_duration_since(t).num_seconds();
            (600 - elapsed).max(0)
        }
        None => 0,
    }
}

/// 确保拿到可用 access token：临近过期先 refresh（带 JWT `iat` 代次保护落盘）；
/// 若 refresh 被判为 refresh token 失效（如 12153），标记 `auth_invalid` 并返回友好中文错误。
pub(crate) async fn ensure_fresh_token(
    state: &Arc<AppState>,
    uid: &str,
) -> crate::error::WmResult<crate::wbauth::AuthTokens> {
    use crate::error::WmError;
    let acc = state.accounts.get(uid).ok_or_else(|| WmError::NotFound("账号不在名册中".into()))?;
    if acc.auth_invalid {
        return Err(WmError::Biz(format!(
            "账号「{}」登录凭证已失效（{}），请先在猫口名册重新网页授权",
            acc.nickname,
            if acc.auth_invalid_reason.is_empty() { "refresh token 已失效" } else { &acc.auth_invalid_reason }
        )));
    }
    let tokens = accounts::load_token(uid)
        .ok_or_else(|| WmError::Credential("无本地凭证，请先网页授权".into()))?;
    if should_refresh(&tokens) && !tokens.refresh_token.is_empty() {
        match state.api.refresh_token(&tokens).await {
            Ok(nt) => {
                let _ = accounts::store_token_guarded(uid, &nt);
                return Ok(accounts::load_token(uid).unwrap_or(nt));
            }
            Err(e) => {
                let msg = e.to_string();
                if crate::api::is_refresh_invalid_error(&msg) {
                    let _ = state.accounts.set_auth_invalid(uid, true, &format!("refresh token 失效：{msg}"));
                    return Err(WmError::Biz("登录凭证已失效（refresh token 无效），请重新网页授权".into()));
                }
                // 非吊销类错误（如临时网络失败）：若 access token 本身还没到期则继续用
                if let Some(exp) = tokens.expires_at {
                    if Utc::now().timestamp_millis() < exp - 30_000 {
                        return Ok(tokens);
                    }
                }
                return Err(e);
            }
        }
    }
    Ok(tokens)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepaliveResult {
    pub uid: String,
    pub nickname: String,
    pub ok: bool,
    pub message: String,
}

/// 主动刷新全部未掉号、未停用账号的 refresh_token（延长 refresh token 生命周期，不消耗积分）。
pub async fn keepalive_tokens(state: Arc<AppState>) -> Vec<KeepaliveResult> {
    let mut out = Vec::new();
    let now_ms = Utc::now().timestamp_millis();
    for acc in state.accounts.enabled_accounts() {
        if acc.auth_invalid {
            continue;
        }
        let Some(tokens) = accounts::load_token(&acc.uid) else { continue };
        if tokens.refresh_token.is_empty() {
            continue;
        }
        if tokens.refresh_expires_at.map(|e| e <= now_ms).unwrap_or(false) {
            let _ = state.accounts.set_auth_invalid(&acc.uid, true, "refresh token 已过有效期");
            out.push(KeepaliveResult { uid: acc.uid, nickname: acc.nickname, ok: false, message: "refresh token 已过期，需重新授权".into() });
            continue;
        }
        let r = match state.api.refresh_token(&tokens).await {
            Ok(nt) => {
                let written = accounts::store_token_guarded(&acc.uid, &nt).unwrap_or(false);
                if !written {
                    // 本机已有更新 token（例如官方桌面端刚刷新过），检查是否仍有效；不失效则恢复凭证标记
                    let cur_ok = accounts::load_token(&acc.uid).map(|c| c.expires_at.map(|e| e > now_ms).unwrap_or(true)).unwrap_or(false);
                    if cur_ok {
                        let _ = state.accounts.set_auth_invalid(&acc.uid, false, "");
                    }
                }
                KeepaliveResult {
                    uid: acc.uid.clone(),
                    nickname: acc.nickname.clone(),
                    ok: true,
                    message: if written { "已刷新 token 保活".into() } else { "本机已有更新凭证，已保留".into() },
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if crate::api::is_refresh_invalid_error(&msg) {
                    let _ = state.accounts.set_auth_invalid(&acc.uid, true, &format!("refresh token 失效：{msg}"));
                    KeepaliveResult { uid: acc.uid.clone(), nickname: acc.nickname.clone(), ok: false, message: "refresh token 已失效，请重新授权".into() }
                } else {
                    KeepaliveResult { uid: acc.uid.clone(), nickname: acc.nickname.clone(), ok: false, message: format!("刷新失败：{}", msg.chars().take(120).collect::<String>()) }
                }
            }
        };
        out.push(r);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    out
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewardClaimAccountResult {
    pub uid: String,
    pub nickname: String,
    pub claimed_count: u32,
    pub details: Vec<String>,
    pub error: Option<String>,
}

/// 只领取「官方已判定达成、尚未领取」的奖励：
/// - 成长任务：仅 accept_status == "completed" 的调 /tasks/{code}/claim；
/// - 连登里程碑：仅 redemption_status.tiers 中状态明确为可兑换的调 /redeem；
/// - 猫猫旅行：仅 state == "arrived"（已到站未领）的调 /travel/claim。
/// 绝不调用任务接受/行为上报接口，绝不伪造遥测。
pub async fn claim_available_rewards(state: Arc<AppState>, uids: Option<Vec<String>>) -> Vec<RewardClaimAccountResult> {
    let mut out = Vec::new();
    for acc in state.accounts.all() {
        if let Some(list) = &uids {
            if !list.contains(&acc.uid) {
                continue;
            }
        } else if !acc.enabled || acc.auth_invalid {
            continue;
        }
        let mut res = RewardClaimAccountResult {
            uid: acc.uid.clone(),
            nickname: acc.nickname.clone(),
            claimed_count: 0,
            details: Vec::new(),
            error: None,
        };
        let tokens = match ensure_fresh_token(&state, &acc.uid).await {
            Ok(t) => t,
            Err(e) => {
                res.error = Some(e.to_string());
                out.push(res);
                continue;
            }
        };

        // 1) 成长任务（仅 completed）
        match state.api.fetch_growth_tasks(&tokens).await {
            Ok(tasks_json) => {
                let todo = crate::api::parse_completed_task_codes(&tasks_json);
                for (code, name) in todo {
                    match state.api.claim_growth_task(&tokens, &code).await {
                        Ok(_) => {
                            res.claimed_count += 1;
                            res.details.push(format!("任务奖励「{name}」已领取"));
                        }
                        Err(e) => res.details.push(format!("任务「{name}」领取失败：{}", short_err(&e.to_string()))),
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
            }
            Err(e) => res.details.push(format!("成长任务查询失败：{}", short_err(&e.to_string()))),
        }

        // 2) 连登里程碑（仅明确可兑换档位）
        if let Ok(streak_json) = state.api.fetch_growth_streak(&tokens).await {
            for tier in crate::api::parse_redeemable_tiers(&streak_json) {
                match state.api.redeem_growth_tier(&tokens, &tier).await {
                    Ok(_) => {
                        res.claimed_count += 1;
                        res.details.push(format!("连登 {tier} 档位奖励已领取"));
                    }
                    Err(e) => res.details.push(format!("连登 {tier} 兑换失败：{}", short_err(&e.to_string()))),
                }
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }

        // 3) 旅行到站奖励（仅 arrived 且官方未领取）
        if let Ok(st) = state.api.buddy_travel_status(&tokens).await {
            if st.state == "arrived" {
                match state.api.buddy_travel_claim(&tokens).await {
                    Ok(_) => {
                        res.claimed_count += 1;
                        res.details.push("已到站的猫猫旅行奖励已领取".into());
                    }
                    Err(e) => res.details.push(format!("旅行奖励领取失败：{}", short_err(&e.to_string()))),
                }
            }
        }

        if res.claimed_count > 0 {
            let _ = refresh_quota(state.clone(), Some(vec![acc.uid.clone()])).await;
        }
        out.push(res);
    }
    out
}

fn short_err(s: &str) -> String {
    s.chars().take(100).collect()
}
