//! Anthropic Messages 协议 ↔ OpenAI Chat Completions 协议双向转换（纯函数 + 流式状态机，便于单测）。
//! 覆盖文本、图片 base64、system 提示、thinking/reasoning_content、tool_use/tool_calls 与 tool_result。

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

/// Anthropic /v1/messages 请求体 -> OpenAI /v1/chat/completions 请求体。
pub fn anthropic_to_openai(body: &Value, default_model: &str) -> Result<Value, String> {
    let obj = body.as_object().ok_or_else(|| "请求体必须是 JSON 对象".to_string())?;
    let model = obj
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_model)
        .to_string();

    let mut messages: Vec<Value> = Vec::new();
    // system：支持字符串或 text block 数组
    if let Some(sys) = obj.get("system") {
        let text = content_to_plain_text(Some(sys));
        if !text.trim().is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }

    let raw_msgs = obj
        .get("messages")
        .and_then(|m| m.as_array())
        .ok_or_else(|| "messages 不能为空".to_string())?;

    for m in raw_msgs {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        match m.get("content") {
            Some(Value::String(s)) => {
                messages.push(json!({"role": role, "content": s}));
            }
            Some(Value::Array(blocks)) if role == "assistant" => {
                let mut text_parts: Vec<String> = Vec::new();
                let mut think_parts: Vec<String> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text" => {
                            if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                                text_parts.push(t.to_string());
                            }
                        }
                        "thinking" => {
                            if let Some(t) = b.get("thinking").and_then(|x| x.as_str()) {
                                think_parts.push(t.to_string());
                            }
                        }
                        "tool_use" => {
                            let id = b.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let args = b.get("input").cloned().unwrap_or_else(|| json!({}));
                            let args_str = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {"name": name, "arguments": args_str}
                            }));
                        }
                        _ => {}
                    }
                }
                let text_join = text_parts.join("");
                let mut msg = json!({"role": "assistant", "content": text_join});
                if !think_parts.is_empty() {
                    msg.as_object_mut().unwrap().insert("reasoning_content".into(), json!(think_parts.join("")));
                }
                if !tool_calls.is_empty() {
                    msg.as_object_mut().unwrap().insert("tool_calls".into(), json!(tool_calls));
                }
                messages.push(msg);
            }
            Some(Value::Array(blocks)) => {
                // user 角色：tool_result 映射为独立的 role=tool 消息（OpenAI 强约束），文本/图片组成 user 消息。
                let mut tool_msgs: Vec<Value> = Vec::new();
                let mut parts: Vec<Value> = Vec::new();
                for b in blocks {
                    let ty = b.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    match ty {
                        "tool_result" => {
                            let tid = b
                                .get("tool_use_id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let txt = content_to_plain_text(b.get("content"));
                            tool_msgs.push(json!({"role": "tool", "tool_call_id": tid, "content": txt}));
                        }
                        "text" => {
                            if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                                parts.push(json!({"type": "text", "text": t}));
                            }
                        }
                        "image" => {
                            if let Some(src) = b.get("source") {
                                if src.get("type").and_then(|t| t.as_str()) == Some("base64") {
                                    let data = src.get("data").and_then(|d| d.as_str()).unwrap_or("");
                                    let mt = src
                                        .get("media_type")
                                        .and_then(|d| d.as_str())
                                        .unwrap_or("image/png");
                                    if !data.is_empty() {
                                        parts.push(json!({
                                            "type": "image_url",
                                            "image_url": {"url": format!("data:{mt};base64,{data}")}
                                        }));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                messages.extend(tool_msgs);
                if !parts.is_empty() {
                    // 只有纯文本时压成普通字符串，兼容性最好；含图片时保留 content parts 数组。
                    let only_text = parts.iter().all(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"));
                    if only_text {
                        let joined: String = parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("");
                        messages.push(json!({"role": "user", "content": joined}));
                    } else {
                        messages.push(json!({"role": "user", "content": parts}));
                    }
                }
            }
            _ => {
                if role == "user" || role == "assistant" {
                    messages.push(json!({"role": role, "content": ""}));
                }
            }
        }
    }

    let mut out = json!({
        "model": model,
        "messages": messages,
        "stream": obj.get("stream").and_then(|s| s.as_bool()).unwrap_or(false),
    });
    let o = out.as_object_mut().unwrap();
    for k in ["max_tokens", "temperature", "top_p"] {
        if let Some(v) = obj.get(k).filter(|v| !v.is_null()) {
            o.insert(k.to_string(), v.clone());
        }
    }
    if let Some(stop) = obj.get("stop_sequences").and_then(|s| s.as_array()).filter(|a| !a.is_empty()) {
        o.insert("stop".into(), json!(stop));
    }

    // 工具定义：Anthropic input_schema -> OpenAI parameters（兼容已传 OpenAI 格式的 tools）
    if let Some(tools) = obj.get("tools").and_then(|t| t.as_array()).filter(|a| !a.is_empty()) {
        let mut otools = Vec::new();
        for t in tools {
            if t.get("type").and_then(|x| x.as_str()) == Some("function") && t.get("function").is_some() {
                otools.push(t.clone());
                continue;
            }
            let name = t.get("name").and_then(|x| x.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            otools.push(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": t.get("description").and_then(|x| x.as_str()).unwrap_or(""),
                    "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}}))
                }
            }));
        }
        if !otools.is_empty() {
            o.insert("tools".into(), json!(otools));
        }
    }

    if let Some(tc) = obj.get("tool_choice") {
        let mapped = if let Some(s) = tc.as_str() {
            match s {
                "auto" => json!("auto"),
                "any" | "required" => json!("required"),
                "none" => json!("none"),
                _ => json!(s),
            }
        } else if let Some(ty) = tc.get("type").and_then(|x| x.as_str()) {
            match ty {
                "auto" => json!("auto"),
                "any" => json!("required"),
                "none" => json!("none"),
                "tool" => {
                    let name = tc.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    json!({"type": "function", "function": {"name": name}})
                }
                _ => Value::Null,
            }
        } else {
            Value::Null
        };
        if !mapped.is_null() {
            o.insert("tool_choice".into(), mapped);
        }
    }

    Ok(out)
}

fn content_to_plain_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.clone()),
                Value::Object(_) => {
                    if b.get("type").and_then(|t| t.as_str()).unwrap_or("text") == "text" {
                        b.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

pub fn map_finish_reason(fr: &str) -> &'static str {
    match fr {
        "tool_calls" | "function_call" => "tool_use",
        "length" => "max_tokens",
        "stop" => "end_turn",
        _ => "end_turn",
    }
}

/// OpenAI chat.completion JSON -> Anthropic message JSON。
pub fn openai_json_to_anthropic(resp: &Value, model: &str) -> Value {
    let raw_id = resp.get("id").and_then(|x| x.as_str()).unwrap_or("");
    let id = if raw_id.starts_with("msg_") {
        raw_id.to_string()
    } else if raw_id.is_empty() {
        format!("msg_{}", chrono::Utc::now().timestamp_millis())
    } else {
        format!("msg_{raw_id}")
    };
    let ch = resp.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first());
    let msg = ch.and_then(|c| c.get("message"));
    let mut content: Vec<Value> = Vec::new();
    if let Some(m) = msg {
        let rc = m
            .get("reasoning_content")
            .and_then(|x| x.as_str())
            .or_else(|| m.get("reasoning").and_then(|x| x.as_str()))
            .unwrap_or("");
        if !rc.is_empty() {
            content.push(json!({"type": "thinking", "thinking": rc}));
        }
        let c = content_to_plain_text(m.get("content"));
        if !c.is_empty() {
            content.push(json!({"type": "text", "text": c}));
        }
        if let Some(tcs) = m.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let fname = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let raw_args = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("{}");
                let input: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                content.push(json!({
                    "type": "tool_use",
                    "id": if id.is_empty() { format!("toolu_{}", content.len()) } else { id },
                    "name": fname,
                    "input": input,
                }));
            }
        }
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let fr = ch
        .and_then(|c| c.get("finish_reason"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let has_tool_use = content.iter().any(|b| b.get("type").and_then(|x| x.as_str()) == Some("tool_use"));
    let stop_reason = if fr.is_empty() && has_tool_use {
        "tool_use"
    } else {
        map_finish_reason(fr)
    };

    let usage = resp.get("usage");
    let in_tok = usage
        .and_then(|u| u.get("prompt_tokens").or_else(|| u.get("input_tokens")))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let out_tok = usage
        .and_then(|u| u.get("completion_tokens").or_else(|| u.get("output_tokens")))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);

    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {"input_tokens": in_tok, "output_tokens": out_tok}
    })
}

#[derive(Debug, Clone)]
enum OpenBlock {
    Thinking(usize),
    Text(usize),
    Tool(usize),
}

/// 上游 OpenAI SSE -> Anthropic SSE 增量状态机：支持任意字节切分边界与多 tool_call 交错。
pub struct AnthropicSseTransformer {
    byte_buf: Vec<u8>,
    started: bool,
    finalized: bool,
    msg_id: String,
    model: String,
    next_index: usize,
    open_block: Option<OpenBlock>,
    opened_tool_blocks: HashSet<usize>,
    tc_block_index: HashMap<u64, usize>,
    tc_ids: HashMap<u64, String>,
    tc_names: HashMap<u64, String>,
    input_tokens: i64,
    output_tokens: i64,
    finish_reason: String,
}

impl Default for AnthropicSseTransformer {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicSseTransformer {
    pub fn new() -> Self {
        Self {
            byte_buf: Vec::new(),
            started: false,
            finalized: false,
            msg_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            model: String::new(),
            next_index: 0,
            open_block: None,
            opened_tool_blocks: HashSet::new(),
            tc_block_index: HashMap::new(),
            tc_ids: HashMap::new(),
            tc_names: HashMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            finish_reason: String::new(),
        }
    }

    fn sse_event(event: &str, data: &Value) -> String {
        format!("event: {event}\ndata: {}\n\n", serde_json::to_string(data).unwrap_or_default())
    }

    fn close_open_block(&mut self, out: &mut String) {
        if let Some(ob) = self.open_block.take() {
            let idx = match ob {
                OpenBlock::Thinking(i) | OpenBlock::Text(i) | OpenBlock::Tool(i) => i,
            };
            out.push_str(&Self::sse_event("content_block_stop", &json!({"type":"content_block_stop","index":idx})));
        }
    }

    fn ensure_start(&mut self, out: &mut String) {
        if !self.started {
            self.started = true;
            out.push_str(&Self::sse_event(
                "message_start",
                &json!({
                    "type": "message_start",
                    "message": {
                        "id": self.msg_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": self.input_tokens, "output_tokens": 0}
                    }
                }),
            ));
        }
    }

    fn update_usage(&mut self, v: &Value) {
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            if let Some(x) = u.get("prompt_tokens").or_else(|| u.get("input_tokens")).and_then(|x| x.as_i64()) {
                if x > 0 {
                    self.input_tokens = x;
                }
            }
            if let Some(x) = u.get("completion_tokens").or_else(|| u.get("output_tokens")).and_then(|x| x.as_i64()) {
                if x > 0 {
                    self.output_tokens = x;
                }
            }
        }
    }

    fn handle_value(&mut self, v: &Value, out: &mut String) {
        if let Some(id) = v.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            if self.model.is_empty() || !self.started {
                let clean = id.strip_prefix("chatcmpl-").unwrap_or(id);
                self.msg_id = format!("msg_{clean}");
            }
        }
        if let Some(m) = v.get("model").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            self.model = m.to_string();
        }
        self.update_usage(v);
        let Some(ch) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) else {
            return;
        };
        self.ensure_start(out);
        if let Some(delta) = ch.get("delta") {
            let rc = delta
                .get("reasoning_content")
                .and_then(|x| x.as_str())
                .or_else(|| delta.get("reasoning").and_then(|x| x.as_str()))
                .unwrap_or("");
            if !rc.is_empty() {
                let need_new = !matches!(self.open_block, Some(OpenBlock::Thinking(_)));
                if need_new {
                    self.close_open_block(out);
                    let idx = self.next_index;
                    self.next_index += 1;
                    out.push_str(&Self::sse_event(
                        "content_block_start",
                        &json!({"type":"content_block_start","index":idx,"content_block":{"type":"thinking","thinking":""}}),
                    ));
                    self.open_block = Some(OpenBlock::Thinking(idx));
                }
                let idx = match self.open_block {
                    Some(OpenBlock::Thinking(i)) => i,
                    _ => 0,
                };
                out.push_str(&Self::sse_event(
                    "content_block_delta",
                    &json!({"type":"content_block_delta","index":idx,"delta":{"type":"thinking_delta","thinking":rc}}),
                ));
            }

            if let Some(c) = delta.get("content").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                let need_new = !matches!(self.open_block, Some(OpenBlock::Text(_)));
                if need_new {
                    self.close_open_block(out);
                    let idx = self.next_index;
                    self.next_index += 1;
                    out.push_str(&Self::sse_event(
                        "content_block_start",
                        &json!({"type":"content_block_start","index":idx,"content_block":{"type":"text","text":""}}),
                    ));
                    self.open_block = Some(OpenBlock::Text(idx));
                }
                let idx = match self.open_block {
                    Some(OpenBlock::Text(i)) => i,
                    _ => 0,
                };
                out.push_str(&Self::sse_event(
                    "content_block_delta",
                    &json!({"type":"content_block_delta","index":idx,"delta":{"type":"text_delta","text":c}}),
                ));
            }

            if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    let tc_idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0);
                    if let Some(id) = tc.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                        self.tc_ids.insert(tc_idx, id.to_string());
                    }
                    if let Some(name) = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        self.tc_names.insert(tc_idx, name.to_string());
                    }
                    let b_idx = match self.tc_block_index.get(&tc_idx) {
                        Some(b) => *b,
                        None => {
                            let b = self.next_index;
                            self.next_index += 1;
                            self.tc_block_index.insert(tc_idx, b);
                            b
                        }
                    };
                    if !matches!(self.open_block, Some(OpenBlock::Tool(i)) if i == b_idx) {
                        self.close_open_block(out);
                        if !self.opened_tool_blocks.contains(&b_idx) {
                            self.opened_tool_blocks.insert(b_idx);
                            out.push_str(&Self::sse_event(
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": b_idx,
                                    "content_block": {
                                        "type": "tool_use",
                                        "id": self.tc_ids.get(&tc_idx).cloned().unwrap_or_else(|| format!("toolu_{b_idx}")),
                                        "name": self.tc_names.get(&tc_idx).cloned().unwrap_or_default(),
                                        "input": {}
                                    }
                                }),
                            ));
                        }
                        self.open_block = Some(OpenBlock::Tool(b_idx));
                    }
                    if let Some(args) = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        out.push_str(&Self::sse_event(
                            "content_block_delta",
                            &json!({"type":"content_block_delta","index":b_idx,"delta":{"type":"input_json_delta","partial_json":args}}),
                        ));
                    }
                }
            }
        }
        if let Some(fr) = ch.get("finish_reason").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            self.finish_reason = fr.to_string();
        }
    }

    fn finalize_events(&mut self) -> String {
        let mut out = String::new();
        if self.finalized {
            return out;
        }
        self.finalized = true;
        self.ensure_start(&mut out);
        self.close_open_block(&mut out);
        if self.next_index == 0 {
            // Anthropic message content 不能为空数组：无任何输出时补一个空 text block。
            out.push_str(&Self::sse_event(
                "content_block_start",
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ));
            out.push_str(&Self::sse_event("content_block_stop", &json!({"type":"content_block_stop","index":0})));
        }
        let sr = if self.finish_reason.is_empty() {
            if !self.tc_block_index.is_empty() { "tool_use" } else { "end_turn" }
        } else {
            map_finish_reason(&self.finish_reason)
        };
        out.push_str(&Self::sse_event(
            "message_delta",
            &json!({"type":"message_delta","delta":{"stop_reason":sr,"stop_sequence":null},"usage":{"output_tokens":self.output_tokens}}),
        ));
        out.push_str(&Self::sse_event("message_stop", &json!({"type":"message_stop"})));
        out
    }

    pub fn feed(&mut self, chunk: &[u8]) -> String {
        if self.finalized {
            return String::new();
        }
        self.byte_buf.extend_from_slice(chunk);
        let mut out = String::new();
        while let Some(pos) = self.byte_buf.iter().position(|b| *b == b'\n') {
            let line_bytes: Vec<u8> = self.byte_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(payload) = trimmed.strip_prefix("data:") else { continue };
            let payload = payload.trim();
            if payload == "[DONE]" {
                out.push_str(&self.finalize_events());
                break;
            }
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                self.handle_value(&v, &mut out);
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.byte_buf.is_empty() {
            let rest = std::mem::take(&mut self.byte_buf);
            let line = String::from_utf8_lossy(&rest);
            if let Some(payload) = line.trim().strip_prefix("data:") {
                let p = payload.trim();
                if p != "[DONE]" {
                    if let Ok(v) = serde_json::from_str::<Value>(p) {
                        self.handle_value(&v, &mut out);
                    }
                }
            }
        }
        out.push_str(&self.finalize_events());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 请求转换覆盖_system_工具_工具结果与图片() {
        let req = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "system": [{"type": "text", "text": "你是助手"}],
            "tools": [{"name": "get_weather", "description": "查天气", "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}],
            "tool_choice": {"type": "tool", "name": "get_weather"},
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "查下北京天气"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "需要调工具"},
                    {"type": "text", "text": "我来查"},
                    {"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {"city": "北京"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": [{"type": "text", "text": "晴 25 度"}]}
                ]}
            ]
        });
        let o = anthropic_to_openai(&req, "default-m").unwrap();
        assert_eq!(o["model"], "claude-sonnet-4-5");
        assert_eq!(o["max_tokens"], 1024);
        let msgs = o["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"][1]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(msgs[2]["reasoning_content"], "需要调工具");
        assert_eq!(msgs[2]["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
        assert_eq!(msgs[3]["content"], "晴 25 度");
        assert_eq!(o["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(o["tool_choice"]["function"]["name"], "get_weather");
    }

    #[test]
    fn 非流式响应映射_thinking_与工具调用() {
        let resp = json!({
            "id": "abc",
            "model": "m1",
            "choices": [{"index": 0, "message": {
                "role": "assistant", "content": "好的",
                "reasoning_content": "先想一下",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"x\":1}"}}]
            }, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 8}
        });
        let a = openai_json_to_anthropic(&resp, "m1");
        assert_eq!(a["type"], "message");
        assert_eq!(a["stop_reason"], "tool_use");
        assert_eq!(a["content"][0]["type"], "thinking");
        assert_eq!(a["content"][1]["type"], "text");
        assert_eq!(a["content"][2]["type"], "tool_use");
        assert_eq!(a["content"][2]["input"]["x"], 1);
        assert_eq!(a["usage"]["input_tokens"], 12);
        assert_eq!(a["usage"]["output_tokens"], 8);
    }

    #[test]
    fn 流式状态机跨_chunk_断行_思考_文本_工具交错全链路() {
        let raw = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"想\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"完\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"正文\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc0\",\"type\":\"function\",\"function\":{\"name\":\"foo\",\"arguments\":\"{\\\"a\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut tr = AnthropicSseTransformer::new();
        let mut full = String::new();
        // 按不规则字节边界切片（含多字节汉字中间切开）
        for chunk in raw.as_bytes().chunks(7) {
            full.push_str(&tr.feed(chunk));
        }
        full.push_str(&tr.finish());
        assert!(full.contains("event: message_start"));
        assert!(full.contains("\"type\":\"thinking_delta\""));
        assert!(full.contains("\"type\":\"text_delta\""));
        assert!(full.contains("\"type\":\"tool_use\""));
        assert!(full.contains("\"partial_json\""));
        assert!(full.contains("\"name\":\"foo\""));
        assert!(full.contains("event: message_stop"));
        assert!(full.contains("\"stop_reason\":\"tool_use\""));

        // 解析所有 content_block_start 检查 index 严格递增且不重复
        let mut indices: Vec<usize> = Vec::new();
        for line in full.lines() {
            if let Some(p) = line.strip_prefix("data: ") {
                if let Ok(v) = serde_json::from_str::<Value>(p) {
                    if v["type"] == "content_block_start" {
                        indices.push(v["index"].as_u64().unwrap() as usize);
                    }
                }
            }
        }
        assert_eq!(indices.len(), 3, "thinking + text + tool_use 共 3 个内容块");
        assert_eq!(indices, vec![0, 1, 2]);

        // partial_json 拼接起来必须是合法 JSON
        let mut pj = String::new();
        for line in full.lines() {
            if let Some(p) = line.strip_prefix("data: ") {
                if let Ok(v) = serde_json::from_str::<Value>(p) {
                    if v["type"] == "content_block_delta" && v["delta"]["type"] == "input_json_delta" {
                        pj.push_str(v["delta"]["partial_json"].as_str().unwrap());
                    }
                }
            }
        }
        let parsed: Value = serde_json::from_str(&pj).unwrap();
        assert_eq!(parsed["a"], 1);
    }
}
