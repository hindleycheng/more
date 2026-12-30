//! 外围集成：免 GitHub API 限流的版本更新检查、Claude Code / OpenCode 客户端配置预览与写入。

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::cli_switch::write_text_with_backup;
use crate::error::{WmError, WmResult};
use crate::state::AppState;

/// 从 GitHub Releases latest 重定向 URL 中解析 tag（如 https://github.com/a/b/releases/tag/v0.2.0 -> v0.2.0）。
pub fn parse_latest_tag_from_url(url: &str) -> Option<String> {
    let pos = url.find("/releases/tag/")?;
    let tag = url[pos + "/releases/tag/".len()..].split(['?', '#']).next()?.trim();
    if tag.is_empty() { None } else { Some(tag.to_string()) }
}

/// 语义化版本比较（忽略前导 v，按数值段比较）：a < b 返回 Less。
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let pa: Vec<u64> = a.trim().trim_start_matches(['v', 'V']).split('.').map(|s| s.split('-').next().unwrap_or("0").parse().unwrap_or(0)).collect();
    let pb: Vec<u64> = b.trim().trim_start_matches(['v', 'V']).split('.').map(|s| s.split('-').next().unwrap_or("0").parse().unwrap_or(0)).collect();
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// 走 https://github.com/.../releases/latest 302 跳转读 tag，不调用 api.github.com（避开匿名 60 次/小时限流）。
pub async fn check_update() -> WmResult<Value> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let client = reqwest::Client::builder()
        .user_agent("More-update-check")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?;
    let resp = client.get("https://github.com/hindleycheng/more/releases/latest").send().await?;
    if !resp.status().is_success() {
        return Err(WmError::Upstream(format!("检查更新失败：GitHub 返回 HTTP {}", resp.status())));
    }
    let final_url = resp.url().to_string();
    let tag = parse_latest_tag_from_url(&final_url);
    let has_update = tag.as_deref().map(|t| version_cmp(&current, t) == std::cmp::Ordering::Less).unwrap_or(false);
    let release_url = tag
        .as_ref()
        .map(|t| format!("https://github.com/hindleycheng/more/releases/tag/{t}"))
        .unwrap_or_else(|| "https://github.com/hindleycheng/more/releases".into());
    Ok(json!({
        "currentVersion": current,
        "latestVersion": tag,
        "hasUpdate": has_update,
        "releaseUrl": release_url,
        "checkedVia": "github.com/releases/latest (无 API 限流)",
    }))
}

fn read_json_object_if_exists(path: &PathBuf) -> WmResult<serde_json::Map<String, Value>> {
    if !path.exists() {
        return Ok(serde_json::Map::new());
    }
    let raw = std::fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(WmError::Config(format!("配置文件 {} 不是合法 JSON 对象，未做任何修改", path.display()))),
    }
}

fn anthropic_base_url(ps: &crate::state::ProxySettings) -> String {
    // Anthropic SDK 会自动拼接 /v1/messages，因此这里不带 /v1。
    format!("http://{}:{}", ps.host, ps.port)
}

pub fn client_config_preview(state: &AppState, target: &str) -> WmResult<Value> {
    let ps = state.proxy_settings();
    match target {
        "claude-code" => {
            let path = dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".claude").join("settings.json");
            let mut root = read_json_object_if_exists(&path)?;
            let mut env = root.get("env").and_then(|e| e.as_object()).cloned().unwrap_or_default();
            env.insert("ANTHROPIC_BASE_URL".into(), json!(anthropic_base_url(&ps)));
            env.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(ps.api_key));
            env.insert("ANTHROPIC_MODEL".into(), json!(ps.default_model));
            let small = if !ps.route_light_model.trim().is_empty() { ps.route_light_model.trim() } else { ps.default_model.as_str() };
            env.insert("ANTHROPIC_SMALL_FAST_MODEL".into(), json!(small));
            root.insert("env".into(), Value::Object(env));
            let merged = Value::Object(root);
            Ok(json!({
                "target": target,
                "path": path.to_string_lossy(),
                "content": serde_json::to_string_pretty(&merged)?,
                "note": "Claude Code 通过 Anthropic /v1/messages 协议接入。保存设置后（反代已启用）点击写入即可生效；重启 Claude Code 会话后使用。",
            }))
        }
        "opencode" => {
            let path = dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".config").join("opencode").join("opencode.json");
            let mut root = read_json_object_if_exists(&path)?;
            root.entry("$schema".to_string()).or_insert_with(|| json!("https://opencode.ai/config.json"));
            let mut providers = root.get("provider").and_then(|p| p.as_object()).cloned().unwrap_or_default();
            let mut models = serde_json::Map::new();
            for m in state.models_cache.lock().unwrap().iter() {
                if let Some(id) = m.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                    models.insert(id.to_string(), json!({"name": id}));
                }
            }
            models.entry(ps.default_model.clone()).or_insert_with(|| json!({"name": ps.default_model}));
            providers.insert(
                "more".into(),
                json!({
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "More 猫窝号池",
                    "options": {
                        "baseURL": format!("http://{}:{}/v1", ps.host, ps.port),
                        "apiKey": ps.api_key,
                    },
                    "models": models,
                }),
            );
            root.insert("provider".into(), Value::Object(providers));
            let merged = Value::Object(root);
            Ok(json!({
                "target": target,
                "path": path.to_string_lossy(),
                "content": serde_json::to_string_pretty(&merged)?,
                "note": "OpenCode 使用 OpenAI 兼容 provider。写入后在 OpenCode 里选择模型 more/<模型ID> 即可使用号池。",
            }))
        }
        _ => Err(WmError::Config(format!("不支持的客户端目标 {target}（支持 claude-code / opencode）"))),
    }
}

pub fn client_config_write(state: &AppState, target: &str) -> WmResult<Value> {
    let pv = client_config_preview(state, target)?;
    let path = PathBuf::from(pv.get("path").and_then(|x| x.as_str()).unwrap_or(""));
    let content = pv.get("content").and_then(|x| x.as_str()).unwrap_or("{}").to_string();
    let backup = write_text_with_backup(&path, &content)?;
    Ok(json!({
        "ok": true,
        "path": path.to_string_lossy(),
        "backupPath": backup.map(|p| p.to_string_lossy().to_string()),
        "message": format!("已写入 {}（原配置已先备份）。", path.display()),
    }))
}

/// 用系统默认浏览器打开 https 链接（只允许 https://，防止任意命令执行）。
pub fn open_external_https(url: &str) -> WmResult<()> {
    if !url.starts_with("https://") {
        return Err(WmError::Config("只允许打开 https:// 链接".into()));
    }
    if url.contains('"') || url.contains(' ') || url.contains('\n') {
        return Err(WmError::Config("链接格式非法".into()));
    }
    if cfg!(target_os = "windows") {
        std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()?;
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 版本比较与_tag_解析() {
        assert_eq!(parse_latest_tag_from_url("https://github.com/hindleycheng/more/releases/tag/v0.2.0"), Some("v0.2.0".into()));
        assert_eq!(parse_latest_tag_from_url("https://github.com/hindleycheng/more/releases"), None);
        assert_eq!(version_cmp("0.1.4", "v0.2.0"), std::cmp::Ordering::Less);
        assert_eq!(version_cmp("0.2.0", "v0.2.0"), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp("0.10.0", "0.2.0"), std::cmp::Ordering::Greater);
    }
}
