//! CodeBuddy CLI 后续会话默认账号切换/轮换 + 桌面客户端登录凭证安全切换。
//!
//! 安全边界：
//! - CLI 只改 `~/.codebuddy/settings.json`（Windows 写 env.CODEBUDDY_AUTH_TOKEN；macOS/Linux 写 apiKeyHelper
//!   指向读取本机文件的脚本），先备份再写入，保留 settings.json 中的其它所有配置；
//! - 正在运行的 CodeBuddy CLI 会话不会被强杀，也不会被改写当前会话状态——只影响之后新加载/重启的会话；
//! - 桌面客户端凭证文件先备份到 More 备份目录与原文件旁，绝不强制结束用户桌面进程。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use chrono::Local;
use serde_json::{json, Map, Value};

use crate::error::{WmError, WmResult};
use crate::platform::{more_paths, workbuddy_paths};
use crate::state::AppState;
use crate::wbauth;

pub fn cli_settings_path() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".codebuddy").join("settings.json")
}

fn state_file() -> PathBuf {
    more_paths().root.join("cli-rotate-state.json")
}

/// 纯函数：向 settings.json 写入 env.CODEBUDDY_AUTH_TOKEN（保留其它字段；剥离可能的 "Bearer " 前缀）。
/// 若文件已存在但不是合法 JSON 对象，返回错误而不是覆盖用户原文件。
pub fn patch_cli_env_token(raw: &str, access_token: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let mut root: Map<String, Value> = if trimmed.is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(m)) => m,
            _ => return Err("~/.codebuddy/settings.json 不是合法的 JSON 对象，已中止写入以保护原文件".into()),
        }
    };
    if root.contains_key("env") && !root.get("env").unwrap().is_object() {
        return Err("settings.json 中 env 字段不是对象，已中止写入".into());
    }
    let env = root
        .entry("env".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .unwrap();
    let clean = access_token.trim().strip_prefix("Bearer ").unwrap_or(access_token.trim()).to_string();
    env.insert("CODEBUDDY_AUTH_TOKEN".into(), Value::String(clean));
    // 若此前配置了 More 自己的 apiKeyHelper，切回 env 模式时清理掉避免双轨冲突
    if root
        .get("apiKeyHelper")
        .and_then(|v| v.as_str())
        .map(|s| s.contains("more-apikey-helper"))
        .unwrap_or(false)
    {
        root.remove("apiKeyHelper");
    }
    serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())
}

/// 纯函数：写入 apiKeyHelper 路径（macOS/Linux 使用），同时移除 env.CODEBUDDY_AUTH_TOKEN 避免遮蔽。
pub fn patch_cli_helper(raw: &str, helper_path: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let mut root: Map<String, Value> = if trimmed.is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(m)) => m,
            _ => return Err("settings.json 不是合法的 JSON 对象，已中止写入".into()),
        }
    };
    if root.contains_key("env") && !root.get("env").unwrap().is_object() {
        return Err("settings.json 中 env 字段不是对象，已中止写入".into());
    }
    if let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) {
        env.remove("CODEBUDDY_AUTH_TOKEN");
    }
    root.insert("apiKeyHelper".into(), Value::String(helper_path.to_string()));
    serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())
}

pub fn settings_env_token(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let s = v.get("env")?.get("CODEBUDDY_AUTH_TOKEN")?.as_str()?;
    let clean = s.trim().strip_prefix("Bearer ").unwrap_or(s.trim()).to_string();
    if clean.is_empty() { None } else { Some(clean) }
}

/// 先备份（原目录 + More Backups 目录各一份），再原子写入。返回备份路径（原文件不存在则无备份）。
pub fn write_text_with_backup(path: &Path, content: &str) -> WmResult<Option<PathBuf>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut backup_path = None;
    if path.exists() {
        let orig = std::fs::read(path)?;
        let ts = Local::now().format("%Y%m%d-%H%M%S").to_string();
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("settings.json");
        let sibling = path.parent().unwrap_or_else(|| Path::new(".")).join(format!("{fname}.more-bak-{ts}"));
        std::fs::write(&sibling, &orig)?;
        let bdir = more_paths().backups_dir.clone();
        let _ = std::fs::create_dir_all(&bdir);
        let in_backups = bdir.join(format!("{fname}.more-bak-{ts}"));
        let _ = std::fs::write(&in_backups, &orig);
        backup_path = Some(sibling);
    }

    let tmp = path.with_file_name(format!(
        ".{}.more-tmp-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    std::fs::write(&tmp, content.as_bytes())?;
    if std::fs::rename(&tmp, path).is_err() {
        // Windows 上目标文件已存在时 rename 可能失败：备份已就绪，直接覆盖写并清理临时文件
        let r = std::fs::write(path, content.as_bytes());
        let _ = std::fs::remove_file(&tmp);
        r?;
    }
    Ok(backup_path)
}

fn write_cli_auth(access_token: &str) -> WmResult<Option<PathBuf>> {
    let sp = cli_settings_path();
    let raw = if sp.exists() { std::fs::read_to_string(&sp)? } else { String::new() };
    if cfg!(target_os = "windows") {
        let patched = patch_cli_env_token(&raw, access_token).map_err(WmError::Config)?;
        write_text_with_backup(&sp, &patched)
    } else {
        // macOS / Linux：apiKeyHelper 从受权限保护的文件读取 token，避免把 token 直接拼进命令行
        let cb_dir = sp.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&cb_dir)?;
        let token_file = cb_dir.join(".more-cli-token");
        std::fs::write(&token_file, access_token.trim())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600));
        }
        let script_path = cb_dir.join("more-apikey-helper.sh");
        let script = format!("#!/bin/sh\nprintf 'Bearer %s\\n' \"$(cat '{}')\"\n", token_file.to_string_lossy());
        std::fs::write(&script_path, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
        }
        let patched = patch_cli_helper(&raw, &script_path.to_string_lossy()).map_err(WmError::Config)?;
        write_text_with_backup(&sp, &patched)
    }
}

pub fn read_cli_state() -> Value {
    std::fs::read(state_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({"activeUid": "", "lastRotateMs": 0}))
}

fn write_cli_state(v: &Value) -> WmResult<()> {
    write_text_with_backup(&state_file(), &serde_json::to_string_pretty(v)?)?;
    Ok(())
}

pub fn cli_status(state: &AppState) -> Value {
    let sp = cli_settings_path();
    let raw = if sp.exists() { std::fs::read_to_string(&sp).unwrap_or_default() } else { String::new() };
    let cur_tok = settings_env_token(&raw);
    let cur_helper = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("apiKeyHelper").and_then(|h| h.as_str()).map(|s| s.to_string()));
    let st = read_cli_state();
    // 优先按 state 里记录的 uid 展示；若当前 settings 里的 token 与某账号 vault token 相同，校验一致
    let active_uid = st.get("activeUid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let active_acc = if !active_uid.is_empty() { state.accounts.get(&active_uid) } else { None };
    json!({
        "settingsPath": sp.to_string_lossy(),
        "settingsExists": sp.exists(),
        "configuredViaEnv": cur_tok.is_some(),
        "helperPath": cur_helper,
        "activeUid": active_uid,
        "activeNickname": active_acc.as_ref().map(|a| a.nickname.clone()).unwrap_or_else(|| st.get("activeNickname").and_then(|x| x.as_str()).unwrap_or("").to_string()),
        "updatedAtMs": st.get("updatedAtMs").and_then(|x| x.as_i64()).unwrap_or(0),
        "source": st.get("source").and_then(|x| x.as_str()).unwrap_or(""),
        // 进程环境变量若存在会覆盖 settings.json（提示用户在系统环境变量里删除后重启）
        "processEnvOverride": std::env::var_os("CODEBUDDY_AUTH_TOKEN").is_some(),
    })
}

pub async fn switch_to_account(state: &Arc<AppState>, uid: &str, source: &str) -> WmResult<Value> {
    let tokens = crate::scheduler::ensure_fresh_token(state, uid).await?;
    let acc = state.accounts.get(uid);
    let nickname = acc.as_ref().map(|a| a.nickname.clone()).unwrap_or_else(|| uid.to_string());
    let backup = write_cli_auth(&tokens.access_token)?;
    let prev = read_cli_state();
    let now = chrono::Utc::now().timestamp_millis();
    let last_rotate = if source == "rotate" {
        now
    } else {
        prev.get("lastRotateMs").and_then(|x| x.as_i64()).unwrap_or(0)
    };
    let st = json!({
        "activeUid": uid,
        "activeNickname": nickname,
        "updatedAtMs": now,
        "lastRotateMs": last_rotate,
        "source": source,
    });
    write_cli_state(&st)?;
    Ok(json!({
        "ok": true,
        "activeUid": uid,
        "activeNickname": nickname,
        "backupPath": backup.map(|p| p.to_string_lossy().to_string()),
        "message": format!("CodeBuddy CLI 后续会话默认账号已切换为「{nickname}」。正在运行中的 CLI 会话不受影响，请新开 CLI 或重新加载会话生效。"),
    }))
}

/// 按积分到期紧迫度（复用反代的 FEFO 到期优先排序）挑选最优账号并写入 CLI 默认配置。
pub async fn rotate_best_account(state: &Arc<AppState>, force: bool) -> WmResult<Value> {
    let ps = state.proxy_settings();
    let interval_min = state.settings.read().unwrap().cli_rotate_interval_min.max(1) as i64;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let prev = read_cli_state();
    let last_rotate = prev.get("lastRotateMs").and_then(|x| x.as_i64()).unwrap_or(0);
    if !force && now_ms - last_rotate < interval_min * 60_000 {
        return Ok(json!({"rotated": false, "skipped": true, "reason": format!("距上次轮换不足 {interval_min} 分钟")}));
    }

    let pool: Vec<accounts::Account> = state
        .accounts
        .enabled_accounts()
        .into_iter()
        .filter(|a| !a.auth_invalid && accounts::load_token(&a.uid).is_some())
        .filter(|a| a.quota.as_ref().map(|q| q.valid_remaining_at(now_ms) > 0.0).unwrap_or(true))
        .collect();
    if pool.is_empty() {
        return Err(WmError::Biz("当前没有积分余额大于 0 且凭证健康的可用账号可供 CLI 轮换".into()));
    }
    let ordered = crate::proxy::order_expire_first(pool, ps.expiring_window_days, now_ms, &HashMap::new(), None);
    let best = ordered.first().unwrap();
    let best_uid = best.uid.clone();

    let cur_state_uid = prev.get("activeUid").and_then(|x| x.as_str()).unwrap_or("");
    let tokens = crate::scheduler::ensure_fresh_token(state, &best_uid).await?;
    let raw = if cli_settings_path().exists() {
        std::fs::read_to_string(cli_settings_path()).unwrap_or_default()
    } else {
        String::new()
    };
    let already_same = if cfg!(target_os = "windows") {
        cur_state_uid == best_uid && settings_env_token(&raw).as_deref() == Some(tokens.access_token.as_str())
    } else {
        cur_state_uid == best_uid
    };
    if already_same && !force {
        let mut st = prev.clone();
        st["lastRotateMs"] = json!(now_ms);
        write_cli_state(&st)?;
        return Ok(json!({"rotated": false, "skipped": true, "activeUid": best_uid, "activeNickname": best.nickname, "reason": "最优账号未变化"}));
    }

    switch_to_account(state, &best_uid, "rotate").await
}

use crate::accounts;

/// 桌面客户端登录凭证切换（写 workbuddy-desktop.info，支持 `$wbEncrypted` 信封重加密或明文格式）。
/// 先完整备份原文件；绝不强杀正在运行的 WorkBuddy 进程，由用户自行重启生效。
pub async fn switch_desktop_account(state: &Arc<AppState>, uid: &str) -> WmResult<Value> {
    let tokens = crate::scheduler::ensure_fresh_token(state, uid).await?;
    let paths = workbuddy_paths();
    let file = paths
        .existing_info_file()
        .ok_or_else(|| WmError::NotFound("本机未找到 workbuddy-desktop.info（请先安装并登录过一次 WorkBuddy 桌面客户端）".into()))?;

    let orig_bytes = std::fs::read(&file)?;
    let mut info: Value = serde_json::from_slice(&orig_bytes)
        .map_err(|e| WmError::Crypto(format!("desktop.info 不是合法 JSON，未做任何修改: {e}")))?;
    let auth_obj = info
        .get_mut("auth")
        .and_then(|a| a.as_object_mut())
        .ok_or_else(|| WmError::Crypto("desktop.info 缺少 auth 段".into()))?;

    let uses_envelope = auth_obj.get("accessToken").map(|v| v.is_object()).unwrap_or(true);
    let mk = if uses_envelope { wbauth::resolve_master_key() } else { None };
    if uses_envelope && mk.is_none() {
        return Err(WmError::Crypto(
            "桌面端登录文件采用系统钥匙串加密（$wbEncrypted），当前环境无法解析本机保护密钥。为保护桌面端凭证未做改动；可改用「CodeBuddy CLI 切号」（无加密写入风险），或直接用「网页授权」更新 More 号池。".into(),
        ));
    }

    let enc_field = |plain: &str| -> WmResult<Value> {
        if uses_envelope {
            let key = &mk.as_ref().unwrap().key;
            let env = wbauth::encrypt_envelope(key, plain.as_bytes())?;
            let b = serde_json::to_vec(&env)?;
            Ok(json!({
                "$wbEncrypted": 1,
                "envelope": base64::engine::general_purpose::STANDARD.encode(b)
            }))
        } else {
            Ok(json!(plain))
        }
    };

    auth_obj.insert("accessToken".into(), enc_field(&tokens.access_token)?);
    auth_obj.insert("refreshToken".into(), enc_field(&tokens.refresh_token)?);
    auth_obj.insert("tokenType".into(), json!(if tokens.token_type.is_empty() { "Bearer".into() } else { tokens.token_type.clone() }));
    if let Some(exp) = tokens.expires_at {
        auth_obj.insert("expiresAt".into(), json!(exp));
    }
    if let Some(rexp) = tokens.refresh_expires_at {
        auth_obj.insert("refreshExpiresAt".into(), json!(rexp));
    }
    if !tokens.domain.is_empty() {
        auth_obj.insert("domain".into(), json!(tokens.domain.clone()));
    }
    auth_obj.insert("lastRefreshTime".into(), json!(chrono::Utc::now().timestamp_millis()));

    // account 段优先复用 accounts/allAccounts 里目标账号已有的元数据（保留加密昵称/uin），否则只更新 uid
    let find_meta = |arr_key: &str, info: &Value| -> Option<Value> {
        info.get(arr_key).and_then(|a| a.as_array()).and_then(|list| {
            list.iter()
                .find(|x| x.get("uid").and_then(|u| u.as_str()) == Some(uid))
                .cloned()
        })
    };
    let meta_acc = find_meta("accounts", &info).or_else(|| find_meta("allAccounts", &info));
    if let Some(m) = meta_acc {
        info["account"] = m;
    } else if let Some(acc_obj) = info.get_mut("account").and_then(|a| a.as_object_mut()) {
        acc_obj.insert("uid".into(), json!(uid));
    }

    let ts = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_path = more_paths().backups_dir.join(format!("workbuddy-desktop-info-{ts}.json"));
    std::fs::create_dir_all(more_paths().backups_dir.clone())?;
    std::fs::write(&backup_path, &orig_bytes)?;
    let bpath = write_text_with_backup(&file, &serde_json::to_string_pretty(&info)?)?;

    Ok(json!({
        "ok": true,
        "file": file.to_string_lossy(),
        "backupPath": bpath.or(Some(backup_path)).map(|p: PathBuf| p.to_string_lossy().to_string()),
        "message": "桌面客户端登录凭证已切换并备份原文件。请手动退出并重新打开 WorkBuddy 桌面客户端使新账号生效（应用不会强制关闭你正在使用的客户端）。",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_token_写入保留其它配置且不重复加_bearer() {
        let orig = r#"{"theme":"dark","model":"m1","env":{"FOO":"bar","CODEBUDDY_AUTH_TOKEN":"old"},"other":{"a":1}}"#;
        let out = patch_cli_env_token(orig, "Bearer new-tok-123").unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["model"], "m1");
        assert_eq!(v["other"]["a"], 1);
        assert_eq!(v["env"]["FOO"], "bar");
        assert_eq!(v["env"]["CODEBUDDY_AUTH_TOKEN"], "new-tok-123");
        assert_eq!(settings_env_token(&out).as_deref(), Some("new-tok-123"));
    }

    #[test]
    fn 非法_json_或_env_非对象拒绝覆盖() {
        assert!(patch_cli_env_token("[1,2]", "tok").is_err());
        assert!(patch_cli_env_token("{bad json", "tok").is_err());
        assert!(patch_cli_env_token(r#"{"env":"str"}"#, "tok").is_err());
    }

    #[test]
    fn helper_与_env_互斥清理() {
        let h = patch_cli_helper(r#"{"env":{"CODEBUDDY_AUTH_TOKEN":"x","KEEP":"1"}}"#, "/tmp/more-apikey-helper.sh").unwrap();
        assert!(settings_env_token(&h).is_none());
        assert_eq!(serde_json::from_str::<Value>(&h).unwrap()["env"]["KEEP"], "1");
        let back = patch_cli_env_token(&h, "tok2").unwrap();
        assert!(serde_json::from_str::<Value>(&back).unwrap().get("apiKeyHelper").is_none());
        assert_eq!(settings_env_token(&back).as_deref(), Some("tok2"));
    }
}
