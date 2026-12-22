//! Translation between the Google Gemini `generateContent` API and the OpenAI
//! Chat Completions API, in both directions, plus streaming conversion.
//!
//! Copilot does not expose a native Gemini wire format, so Gemini-compatible
//! requests are translated into OpenAI chat completions, forwarded upstream, and
//! the responses translated back. This mirrors the Anthropic translation path in
//! `anthropic.rs`.

use serde_json::{json, Map, Value};

fn arr(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default()
}

/// Collects the non-thought text from a Gemini `parts` array into a single string.
fn parts_text(parts: &[Value]) -> String {
    parts
        .iter()
        .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("")
}

/// Maps Gemini `generationConfig.thinkingConfig` (`thinkingLevel` or
/// `thinkingBudget`) to an OpenAI `reasoning_effort` string.
fn thinking_config_to_effort(tc: &Value) -> Option<String> {
    if let Some(level) = tc
        .get("thinkingLevel")
        .or_else(|| tc.get("thinking_level"))
        .and_then(Value::as_str)
    {
        let normalized = level.trim().to_ascii_lowercase();
        let effort = match normalized.as_str() {
            "none" | "off" => "none",
            "minimal" => "minimal",
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" | "extra_high" => "xhigh",
            "max" => "max",
            _ => return None,
        };
        return Some(effort.to_string());
    }
    if let Some(budget) = tc
        .get("thinkingBudget")
        .or_else(|| tc.get("thinking_budget"))
        .and_then(Value::as_i64)
    {
        let effort = match budget {
            0 => "none",
            b if b < 0 => "medium", // -1 requests dynamic thinking
            1..=4_096 => "low",
            4_097..=16_384 => "medium",
            16_385..=32_768 => "high",
            _ => "xhigh",
        };
        return Some(effort.to_string());
    }
    None
}

/// Whether any content part carries inline image data (vision request).
pub fn has_image(req: &Value) -> bool {
    arr(req, "contents").iter().any(|c| {
        c.get("parts")
            .and_then(|p| p.as_array())
            .map(|parts| parts.iter().any(|p| p.get("inlineData").is_some()))
            .unwrap_or(false)
    })
}

/// Whether the last content turn is from the model (used for `X-Initiator`).
pub fn is_agent(req: &Value) -> bool {
    arr(req, "contents")
        .last()
        .and_then(|c| c.get("role").and_then(|r| r.as_str()))
        .map(|r| r == "model")
        .unwrap_or(false)
}

/// Builds the OpenAI `content` value from a set of Gemini parts, emitting a
/// multimodal array when inline image data is present and a plain string
/// otherwise.
fn user_content_from_parts(parts: &[Value]) -> Value {
    let has_image = parts.iter().any(|p| p.get("inlineData").is_some());
    if !has_image {
        return Value::String(parts_text(parts));
    }
    let mut out: Vec<Value> = Vec::new();
    for p in parts {
        if let Some(text) = p.get("text").and_then(|t| t.as_str()) {
            if !text.is_empty() {
                out.push(json!({"type": "text", "text": text}));
            }
        } else if let Some(inline) = p.get("inlineData") {
            let mime = inline
                .get("mimeType")
                .and_then(|m| m.as_str())
                .unwrap_or("image/png");
            let data = inline.get("data").and_then(|d| d.as_str()).unwrap_or("");
            out.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{mime};base64,{data}")}
            }));
        }
    }
    Value::Array(out)
}

/// Converts a Gemini `generateContent` request body into an OpenAI chat
/// completions request body. `model` is the resolved upstream model id (the
/// Gemini wire format carries the model in the URL, not the body).
pub fn gemini_to_openai(req: &Value, model: &str, stream: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();

    // System instruction -> system message.
    if let Some(sys) = req
        .get("systemInstruction")
        .or_else(|| req.get("system_instruction"))
    {
        let parts = arr(sys, "parts");
        let text = parts_text(&parts);
        if !text.is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }

    for content in arr(req, "contents") {
        let role = content
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("user");
        let parts = arr(&content, "parts");

        // Function responses become OpenAI tool messages.
        let func_responses: Vec<&Value> = parts
            .iter()
            .filter(|p| p.get("functionResponse").is_some())
            .collect();
        if !func_responses.is_empty() {
            for fr in func_responses {
                let fr = fr.get("functionResponse").unwrap();
                let name = fr.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let response = fr.get("response").cloned().unwrap_or(json!({}));
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": name,
                    "content": serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string())
                }));
            }
            continue;
        }

        // Function calls (model turn) become OpenAI assistant tool_calls.
        let func_calls: Vec<&Value> = parts
            .iter()
            .filter(|p| p.get("functionCall").is_some())
            .collect();
        if role == "model" && !func_calls.is_empty() {
            let text = parts_text(&parts);
            let tool_calls: Vec<Value> = func_calls
                .iter()
                .map(|fc| {
                    let fc = fc.get("functionCall").unwrap();
                    let name = fc.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let args = fc.get("args").cloned().unwrap_or(json!({}));
                    json!({
                        "id": name,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string())
                        }
                    })
                })
                .collect();
            messages.push(json!({
                "role": "assistant",
                "content": if text.is_empty() { Value::Null } else { Value::String(text) },
                "tool_calls": tool_calls
            }));
            continue;
        }

        let openai_role = if role == "model" { "assistant" } else { "user" };
        let content_val = if openai_role == "user" {
            user_content_from_parts(&parts)
        } else {
            Value::String(parts_text(&parts))
        };
        messages.push(json!({"role": openai_role, "content": content_val}));
    }

    let mut out = Map::new();
    out.insert("model".into(), Value::String(model.to_string()));
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), Value::Bool(stream));

    // generationConfig -> top-level OpenAI sampling params.
    //
    // Only `topK` and `safetySettings` have no counterpart in the chat
    // completions schema; everything else here maps exactly, and dropping it
    // silently meant a client's `seed` or `candidateCount` had no effect and no
    // explanation.
    if let Some(gc) = req
        .get("generationConfig")
        .or_else(|| req.get("generation_config"))
    {
        if let Some(v) = gc.get("temperature") {
            out.insert("temperature".into(), v.clone());
        }
        if let Some(v) = gc.get("topP").or_else(|| gc.get("top_p")) {
            out.insert("top_p".into(), v.clone());
        }
        if let Some(v) = gc
            .get("maxOutputTokens")
            .or_else(|| gc.get("max_output_tokens"))
        {
            out.insert("max_tokens".into(), v.clone());
        }
        if let Some(v) = gc.get("stopSequences").or_else(|| gc.get("stop_sequences")) {
            out.insert("stop".into(), v.clone());
        }
        if let Some(v) = gc
            .get("candidateCount")
            .or_else(|| gc.get("candidate_count"))
        {
            out.insert("n".into(), v.clone());
        }
        if let Some(v) = gc.get("seed") {
            out.insert("seed".into(), v.clone());
        }
        if let Some(v) = gc
            .get("presencePenalty")
            .or_else(|| gc.get("presence_penalty"))
        {
            out.insert("presence_penalty".into(), v.clone());
        }
        if let Some(v) = gc
            .get("frequencyPenalty")
            .or_else(|| gc.get("frequency_penalty"))
        {
            out.insert("frequency_penalty".into(), v.clone());
        }
        // Gemini asks for JSON with a mime type; chat completions with a
        // response_format object. A schema, when supplied, carries over as a
        // json_schema format.
        let mime = gc
            .get("responseMimeType")
            .or_else(|| gc.get("response_mime_type"))
            .and_then(Value::as_str);
        if mime == Some("application/json") {
            let schema = gc
                .get("responseJsonSchema")
                .or_else(|| gc.get("response_json_schema"))
                .or_else(|| gc.get("responseSchema"))
                .or_else(|| gc.get("response_schema"));
            out.insert(
                "response_format".into(),
                match schema {
                    Some(s) => json!({
                        "type": "json_schema",
                        "json_schema": {"name": "response", "schema": s}
                    }),
                    None => json!({"type": "json_object"}),
                },
            );
        }
        if let Some(tc) = gc
            .get("thinkingConfig")
            .or_else(|| gc.get("thinking_config"))
        {
            if let Some(effort) = thinking_config_to_effort(tc) {
                out.insert("reasoning_effort".into(), Value::String(effort));
            }
        }
    }

    // tools.functionDeclarations -> OpenAI function tools.
    let mut openai_tools: Vec<Value> = Vec::new();
    for tool in arr(req, "tools") {
        for decl in arr(&tool, "functionDeclarations")
            .into_iter()
            .chain(arr(&tool, "function_declarations"))
        {
            openai_tools.push(json!({
                "type": "function",
                "function": {
                    "name": decl.get("name").cloned().unwrap_or(Value::Null),
                    "description": decl.get("description").cloned().unwrap_or(Value::Null),
                    "parameters": decl.get("parametersJsonSchema")
                        .or_else(|| decl.get("parameters_json_schema"))
                        .or_else(|| decl.get("parameters"))
                        .cloned().unwrap_or_else(|| json!({"type": "object"}))
                }
            }));
        }
    }
    if !openai_tools.is_empty() {
        out.insert("tools".into(), Value::Array(openai_tools));
    }

    Value::Object(out)
}

/// Maps an OpenAI finish reason to a Gemini finish reason.
pub fn map_finish_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("stop") | Some("tool_calls") => "STOP",
        Some("length") => "MAX_TOKENS",
        Some("content_filter") => "SAFETY",
        Some("OTHER") => "OTHER",
        _ => "STOP",
    }
}

/// Builds a Gemini `usageMetadata` object from an OpenAI `usage` object.
fn usage_to_gemini(usage: &Value) -> Value {
    let prompt = usage
        .get("prompt_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let completion = usage
        .get("completion_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let total = usage
        .get("total_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(prompt + completion);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|c| c.as_u64())
        .unwrap_or(0);
    let thoughts = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|c| c.as_u64())
        .unwrap_or(0);
    let mut m = json!({
        "promptTokenCount": prompt,
        "candidatesTokenCount": completion,
        "totalTokenCount": total
    });
    if cached > 0 {
        m["cachedContentTokenCount"] = json!(cached);
    }
    if thoughts > 0 {
        m["thoughtsTokenCount"] = json!(thoughts);
    }
    m
}

/// Converts an OpenAI chat-completion response into a Gemini
/// `generateContent` response.
pub fn openai_to_gemini(resp: &Value) -> Value {
    let mut candidates = Vec::new();
    for (position, choice) in arr(resp, "choices").into_iter().enumerate() {
        let mut parts: Vec<Value> = Vec::new();
        if let Some(message) = choice.get("message") {
            if let Some(thought) = message
                .get("reasoning_content")
                .or_else(|| message.get("reasoning"))
                .and_then(|c| c.as_str())
                .filter(|t| !t.is_empty())
            {
                parts.push(json!({"text": thought, "thought": true}));
            }
            if let Some(text) = message.get("content").and_then(|c| c.as_str()) {
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
            }
            if let Some(tool_calls) = message.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tool_calls {
                    let func = tc.get("function");
                    let name = func
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("");
                    let args_str = func
                        .and_then(|f| f.get("arguments"))
                        .and_then(|a| a.as_str())
                        .unwrap_or("{}");
                    let args: Value = serde_json::from_str(args_str).unwrap_or(json!({}));
                    parts.push(json!({
                        "functionCall": {"name": name, "args": args}
                    }));
                }
            }
        }
        candidates.push(json!({
            "content": {"role": "model", "parts": parts},
            "finishReason": map_finish_reason(choice["finish_reason"].as_str()),
            "index": choice["index"].as_u64().unwrap_or(position as u64)
        }));
    }

    let usage = resp.get("usage").cloned().unwrap_or(json!({}));
    json!({
        "candidates": candidates,
        "usageMetadata": usage_to_gemini(&usage),
        "modelVersion": resp.get("model").cloned().unwrap_or(Value::Null)
    })
}

/// Upstream can interleave choices or send usage separately after they finish.
#[derive(Default)]
pub(crate) struct StreamCandidates {
    finishes: std::collections::BTreeMap<u64, Option<String>>,
}

impl StreamCandidates {
    pub(crate) fn observe(&mut self, chunk: &Value, model: &Value) -> Option<Value> {
        let mut deltas = Vec::new();
        for (position, choice) in chunk["choices"].as_array()?.iter().enumerate() {
            let index = choice["index"].as_u64().unwrap_or(position as u64);
            let finish = self.finishes.entry(index).or_default();
            if let Some(reason) = choice["finish_reason"].as_str() {
                *finish = Some(reason.to_owned());
            }
            let mut parts = Vec::new();
            if let Some(thought) = choice["delta"]
                .get("reasoning_content")
                .or_else(|| choice["delta"].get("reasoning"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                parts.push(json!({"text": thought, "thought": true}));
            }
            if let Some(text) = choice["delta"]["content"]
                .as_str()
                .filter(|t| !t.is_empty())
            {
                parts.push(json!({"text": text}));
            }
            if !parts.is_empty() {
                deltas.push(json!({"index":index,"content":{"role":"model","parts":parts}}));
            }
        }
        (!deltas.is_empty()).then(|| json!({"candidates":deltas,"modelVersion":model}))
    }

    pub(crate) fn finish(mut self, interrupted: bool, usage: &Value, model: &Value) -> Value {
        if self.finishes.is_empty() {
            self.finishes.insert(0, None);
        }
        let candidates: Vec<_> = self.finishes.into_iter().map(|(index, reason)| {
            let reason = reason.as_deref().or(interrupted.then_some("OTHER"));
            json!({"index":index,"content":{"role":"model","parts":[]},"finishReason":map_finish_reason(reason)})
        }).collect();
        json!({"candidates":candidates,"usageMetadata":usage_to_gemini(usage),"modelVersion":model})
    }
}

/// Builds a single Gemini streaming chunk from a text delta.
pub fn gemini_stream_text_chunk(text: &str, model: &Value) -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": text}]},
            "index": 0
        }],
        "modelVersion": model.clone()
    })
}

/// Builds the final Gemini streaming chunk carrying the finish reason and usage.
pub fn gemini_stream_final_chunk(finish: Option<&str>, usage: &Value, model: &Value) -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": []},
            "finishReason": map_finish_reason(finish),
            "index": 0
        }],
        "usageMetadata": usage_to_gemini(usage),
        "modelVersion": model.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_text_request() {
        let req = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "systemInstruction": {"parts": [{"text": "be nice"}]}
        });
        let out = gemini_to_openai(&req, "gpt-4o", false);
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["messages"][0]["content"], "be nice");
        assert_eq!(out["messages"][1]["role"], "user");
        assert_eq!(out["messages"][1]["content"], "hello");
        assert_eq!(out["model"], "gpt-4o");
    }

    #[test]
    fn generation_config_maps_params() {
        let req = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": {"temperature": 0.5, "maxOutputTokens": 256, "topP": 0.9}
        });
        let out = gemini_to_openai(&req, "m", false);
        assert_eq!(out["temperature"], 0.5);
        assert_eq!(out["max_tokens"], 256);
        assert_eq!(out["top_p"], 0.9);
    }

    /// Everything in `generationConfig` with an exact chat-completions
    /// counterpart has to carry over. These used to be dropped silently, so a
    /// client's `seed` had no effect and nothing said why.
    #[test]
    fn generation_config_maps_the_rest() {
        let req = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": {
                "candidateCount": 2,
                "seed": 42,
                "presencePenalty": 0.3,
                "frequencyPenalty": 0.4,
                "stopSequences": ["END"]
            }
        });
        let out = gemini_to_openai(&req, "m", false);
        assert_eq!(out["n"], 2);
        assert_eq!(out["seed"], 42);
        assert_eq!(out["presence_penalty"], 0.3);
        assert_eq!(out["frequency_penalty"], 0.4);
        assert_eq!(out["stop"], json!(["END"]));
    }

    #[test]
    fn response_mime_type_becomes_response_format() {
        let plain = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"responseMimeType": "application/json"}
            }),
            "m",
            false,
        );
        assert_eq!(plain["response_format"], json!({"type": "json_object"}));

        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let with_schema = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {
                    "responseMimeType": "application/json",
                    "responseSchema": schema
                }
            }),
            "m",
            false,
        );
        assert_eq!(with_schema["response_format"]["type"], "json_schema");
        assert_eq!(
            with_schema["response_format"]["json_schema"]["schema"],
            schema
        );

        // A plain-text turn must not acquire a response_format it never asked for.
        let text = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"responseMimeType": "text/plain"}
            }),
            "m",
            false,
        );
        assert!(text.get("response_format").is_none());
    }

    /// `topK` and `safetySettings` have no counterpart in the chat completions
    /// schema. Asserting they stay out keeps the dashboard's "dropped in
    /// translation" note honest.
    #[test]
    fn params_without_counterparts_are_not_invented() {
        let out = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"topK": 32},
                "safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT",
                                    "threshold": "BLOCK_NONE"}]
            }),
            "m",
            false,
        );
        assert!(out.get("top_k").is_none());
        assert!(out.get("topK").is_none());
        assert!(out.get("safetySettings").is_none());
        assert!(out.get("safety_settings").is_none());
    }

    #[test]
    fn function_declarations_become_tools() {
        let req = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"functionDeclarations": [{"name": "get_weather", "description": "d", "parameters": {"type": "object"}}]}]
        });
        let out = gemini_to_openai(&req, "m", false);
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["function"]["name"], "get_weather");
    }

    #[test]
    fn sdk_json_schemas_survive_translation() {
        let schema =
            json!({"type":"object","properties":{"label":{"type":"string"}},"required":["label"]});
        let out = gemini_to_openai(
            &json!({
                "generationConfig":{"responseMimeType":"application/json","responseJsonSchema":schema},
                "tools":[{"functionDeclarations":[{"name":"label","parametersJsonSchema":schema}]}]
            }),
            "m",
            false,
        );
        assert_eq!(out["response_format"]["json_schema"]["schema"], schema);
        assert_eq!(out["tools"][0]["function"]["parameters"], schema);
    }

    #[test]
    fn multiple_choices_remain_independent_in_json_and_streams() {
        let out = openai_to_gemini(&json!({"choices":[
            {"index":1,"message":{"content":"second"},"finish_reason":"length"},
            {"index":0,"message":{"content":"first"},"finish_reason":"stop"}
        ]}));
        let candidates = out["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["index"], 1);
        assert_eq!(
            candidates[0]["content"]["parts"],
            json!([{"text":"second"}])
        );
        assert_eq!(candidates[0]["finishReason"], "MAX_TOKENS");
        assert_eq!(candidates[1]["content"]["parts"], json!([{"text":"first"}]));

        let mut stream = StreamCandidates::default();
        let model = json!("m");
        let event = stream
            .observe(
                &json!({"choices":[
                    {"index":1,"delta":{"content":"second"},"finish_reason":"length"},
                    {"index":0,"delta":{"content":"first"}}
                ]}),
                &model,
            )
            .unwrap();
        assert_eq!(event["candidates"][0]["index"], 1);
        assert_eq!(
            event["candidates"][1]["content"]["parts"][0]["text"],
            "first"
        );
        assert!(stream.observe(&json!({"choices":[]}), &model).is_none());
        let end = stream.finish(true, &json!({"total_tokens":5}), &model);
        assert_eq!(end["candidates"][0]["index"], 0);
        assert_eq!(end["candidates"][0]["finishReason"], "OTHER");
        assert_eq!(end["candidates"][1]["finishReason"], "MAX_TOKENS");
        assert_eq!(end["usageMetadata"]["totalTokenCount"], 5);
    }

    #[test]
    fn model_turn_with_function_call() {
        let req = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "weather?"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "SF"}}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "get_weather", "response": {"temp": 70}}}]}
            ]
        });
        let out = gemini_to_openai(&req, "m", false);
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(msgs[2]["role"], "tool");
    }

    #[test]
    fn response_text_to_gemini() {
        let resp = json!({
            "model": "m",
            "choices": [{"message": {"content": "hello there"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        let out = openai_to_gemini(&resp);
        assert_eq!(
            out["candidates"][0]["content"]["parts"][0]["text"],
            "hello there"
        );
        assert_eq!(out["candidates"][0]["finishReason"], "STOP");
        assert_eq!(out["usageMetadata"]["promptTokenCount"], 10);
        assert_eq!(out["usageMetadata"]["candidatesTokenCount"], 5);
        assert_eq!(out["usageMetadata"]["totalTokenCount"], 15);
    }

    #[test]
    fn response_tool_call_to_gemini() {
        let resp = json!({
            "model": "m",
            "choices": [{
                "message": {"content": null, "tool_calls": [{"id": "1", "type": "function", "function": {"name": "f", "arguments": "{\"x\":1}"}}]},
                "finish_reason": "tool_calls"
            }],
            "usage": {}
        });
        let out = openai_to_gemini(&resp);
        let part = &out["candidates"][0]["content"]["parts"][0];
        assert_eq!(part["functionCall"]["name"], "f");
        assert_eq!(part["functionCall"]["args"]["x"], 1);
    }

    #[test]
    fn detects_image_and_agent() {
        let req = json!({
            "contents": [{"role": "user", "parts": [{"inlineData": {"mimeType": "image/png", "data": "abc"}}]}]
        });
        assert!(has_image(&req));
        let agent_req = json!({"contents": [{"role": "model", "parts": [{"text": "x"}]}]});
        assert!(is_agent(&agent_req));
    }

    #[test]
    fn finish_reason_mapping() {
        assert_eq!(map_finish_reason(Some("stop")), "STOP");
        assert_eq!(map_finish_reason(Some("length")), "MAX_TOKENS");
        assert_eq!(map_finish_reason(Some("content_filter")), "SAFETY");
        assert_eq!(map_finish_reason(None), "STOP");
    }

    #[test]
    fn thinking_config_maps_to_reasoning_effort() {
        let by_level = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"thinkingConfig": {"thinkingLevel": "HIGH"}}
            }),
            "gemini-4-neon",
            false,
        );
        assert_eq!(by_level["reasoning_effort"], "high");

        let by_budget = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"thinkingConfig": {"thinkingBudget": 24000}}
            }),
            "gemini-4-neon",
            false,
        );
        assert_eq!(by_budget["reasoning_effort"], "high");

        let zero_budget = gemini_to_openai(
            &json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {"thinking_config": {"thinking_budget": 0}}
            }),
            "gemini-4-neon",
            false,
        );
        assert_eq!(zero_budget["reasoning_effort"], "none");
    }

    #[test]
    fn thought_parts_are_emitted_on_response_and_ignored_on_replay() {
        let req = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "solve"}]},
                {"role": "model", "parts": [
                    {"text": "internal thought", "thought": true},
                    {"text": "answer"}
                ]}
            ]
        });
        let openai = gemini_to_openai(&req, "gemini-4-neon", false);
        assert_eq!(openai["messages"][1]["content"], "answer");

        let resp = json!({
            "model": "gemini-4-neon",
            "choices": [{
                "message": {"reasoning_content": "step 1", "content": "42"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 8,
                "total_tokens": 18,
                "completion_tokens_details": {"reasoning_tokens": 5}
            }
        });
        let out = openai_to_gemini(&resp);
        assert_eq!(
            out["candidates"][0]["content"]["parts"],
            json!([{"text": "step 1", "thought": true}, {"text": "42"}])
        );
        assert_eq!(out["usageMetadata"]["thoughtsTokenCount"], 5);

        let mut stream = StreamCandidates::default();
        let ev = stream
            .observe(
                &json!({"choices":[{"index":0,"delta":{"reasoning_content":"hmm","content":"ok"}}]}),
                &json!("gemini-4-neon"),
            )
            .unwrap();
        assert_eq!(
            ev["candidates"][0]["content"]["parts"],
            json!([{"text": "hmm", "thought": true}, {"text": "ok"}])
        );
    }
}
