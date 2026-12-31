use serde_json::{json, Value};

/// Convert an Anthropic `/v1/messages` request payload into an OpenAI `/v1/chat/completions` payload.
pub fn anthropic_to_openai_request(req: &Value, target_model: &str) -> Value {
    let mut oai_msgs: Vec<Value> = Vec::new();

    // 1. System prompt
    if let Some(sys) = req.get("system") {
        let sys_text = match sys {
            Value::String(s) => s.clone(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n\n"),
            _ => String::new(),
        };
        if !sys_text.trim().is_empty() {
            oai_msgs.push(json!({ "role": "system", "content": sys_text }));
        }
    }

    // 2. Messages
    if let Some(msgs) = req.get("messages").and_then(|v| v.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            match m.get("content") {
                Some(Value::String(s)) => {
                    oai_msgs.push(json!({ "role": role, "content": s }));
                }
                Some(Value::Array(blocks)) => {
                    let mut parts: Vec<Value> = Vec::new();
                    let mut tool_calls: Vec<Value> = Vec::new();
                    let mut tool_results: Vec<Value> = Vec::new();

                    for b in blocks {
                        let btype = b.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match btype {
                            "text" => {
                                if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                                    parts.push(json!({ "type": "text", "text": t }));
                                }
                            }
                            "image" => {
                                if let Some(src) = b.get("source") {
                                    let mt = src
                                        .get("media_type")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("image/png");
                                    let data =
                                        src.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                    parts.push(json!({
                                        "type": "image_url",
                                        "image_url": { "url": format!("data:{mt};base64,{data}") }
                                    }));
                                }
                            }
                            "tool_use" => {
                                let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("call_1");
                                let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                let input_str = b
                                    .get("input")
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "{}".to_string());
                                tool_calls.push(json!({
                                    "id": id,
                                    "type": "function",
                                    "function": { "name": name, "arguments": input_str }
                                }));
                            }
                            "tool_result" => {
                                let tid = b
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("call_1");
                                let content_str = match b.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(Value::Array(arr)) => arr
                                        .iter()
                                        .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    Some(other) => other.to_string(),
                                    None => String::new(),
                                };
                                tool_results.push(json!({
                                    "role": "tool",
                                    "tool_call_id": tid,
                                    "content": content_str
                                }));
                            }
                            _ => {}
                        }
                    }

                    if !tool_results.is_empty() {
                        oai_msgs.extend(tool_results);
                    }
                    if !parts.is_empty() || !tool_calls.is_empty() {
                        let mut msg_obj = serde_json::Map::new();
                        msg_obj.insert("role".into(), Value::String(role.to_string()));
                        if parts.len() == 1
                            && parts[0].get("type").and_then(|v| v.as_str()) == Some("text")
                        {
                            msg_obj.insert(
                                "content".into(),
                                parts[0].get("text").cloned().unwrap_or(Value::String(String::new())),
                            );
                        } else if !parts.is_empty() {
                            msg_obj.insert("content".into(), Value::Array(parts));
                        } else {
                            msg_obj.insert("content".into(), Value::Null);
                        }
                        if !tool_calls.is_empty() {
                            msg_obj.insert("tool_calls".into(), Value::Array(tool_calls));
                        }
                        oai_msgs.push(Value::Object(msg_obj));
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = serde_json::Map::new();
    out.insert("model".into(), Value::String(target_model.to_string()));
    out.insert("messages".into(), Value::Array(oai_msgs));

    if let Some(mt) = req.get("max_tokens").and_then(|v| v.as_u64()) {
        out.insert("max_tokens".into(), json!(mt));
    }
    if let Some(temp) = req.get("temperature") {
        out.insert("temperature".into(), temp.clone());
    }
    let stream = req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    out.insert("stream".into(), json!(stream));
    if stream {
        out.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    // 3. Tools (skip Anthropic server-side tools like web_search_*)
    if let Some(tools) = req.get("tools").and_then(|v| v.as_array()) {
        let oai_tools: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name")?.as_str()?;
                if t.get("type").and_then(|v| v.as_str()).unwrap_or("").starts_with("web_search") {
                    return None;
                }
                Some(json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": t.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                        "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}}))
                    }
                }))
            })
            .collect();
        if !oai_tools.is_empty() {
            out.insert("tools".into(), Value::Array(oai_tools));
        }
    }

    Value::Object(out)
}

/// Convert a non-streaming OpenAI Chat Completions JSON response into an Anthropic Messages JSON response.
/// Returns `(anthropic_json, input_tokens, output_tokens)`.
pub fn openai_to_anthropic_response(oai: &Value, fallback_model: &str) -> (Value, u64, u64) {
    let id = oai
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("msg_oai_compat");
    let model = oai
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_model);

    let choice = oai
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first());
    let msg = choice.and_then(|c| c.get("message"));
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str())
        .unwrap_or("stop");

    let mut content_blocks: Vec<Value> = Vec::new();
    if let Some(m) = msg {
        if let Some(reasoning) = m.get("reasoning_content").and_then(|v| v.as_str()) {
            if !reasoning.is_empty() {
                content_blocks.push(json!({ "type": "thinking", "thinking": reasoning }));
            }
        }
        if let Some(text) = m.get("content").and_then(|v| v.as_str()) {
            if !text.is_empty() {
                content_blocks.push(json!({ "type": "text", "text": text }));
            }
        }
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                let tid = tc.get("id").and_then(|v| v.as_str()).unwrap_or("call_1");
                let func = tc.get("function");
                let name = func.and_then(|f| f.get("name")).and_then(|v| v.as_str()).unwrap_or("");
                let args_str = func
                    .and_then(|f| f.get("arguments"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}");
                let input_val: Value =
                    serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                content_blocks.push(json!({
                    "type": "tool_use",
                    "id": tid,
                    "name": name,
                    "input": input_val
                }));
            }
        }
    }

    if content_blocks.is_empty() {
        content_blocks.push(json!({ "type": "text", "text": "" }));
    }

    let stop_reason = match finish {
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        _ => "end_turn",
    };

    let in_tok = oai
        .get("usage")
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_tok = oai
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let anth = json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content_blocks,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": in_tok,
            "output_tokens": out_tok
        }
    });

    (anth, in_tok, out_tok)
}

/// Format an Anthropic SSE event frame.
pub fn sse_event(event_name: &str, data: &Value) -> String {
    format!("event: {event_name}\ndata: {}\n\n", data)
}
