//! Codex-specific adapters for the OpenAI `/v1/responses` endpoint.

use serde_json::{json, Value};

/// Rewrites the custom `apply_patch` tool as a standard OpenAI function tool
/// and strips unsupported tool types that Copilot rejects.
pub fn adapt_tools(req: &mut Value) {
    let Some(tools) = req.get("tools").and_then(|t| t.as_array()).cloned() else {
        return;
    };
    let mapped: Vec<Value> = tools
        .into_iter()
        .map(|t| {
            let is_apply_patch = t.get("type").and_then(|x| x.as_str()) == Some("custom")
                && t.get("name").and_then(|n| n.as_str()) == Some("apply_patch");
            if is_apply_patch {
                json!({
                    "type": "function",
                    "name": "apply_patch",
                    "description": "Use the `apply_patch` tool to edit files",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "input": {
                                "type": "string",
                                "description": "The entire contents of the apply_patch command"
                            }
                        },
                        "required": ["input"]
                    },
                    "strict": false
                })
            } else {
                t
            }
        })
        .filter(|t| {
            // Strip unsupported tool types.
            !matches!(
                t.get("type").and_then(|x| x.as_str()),
                Some("image_generation")
            )
        })
        .collect();
    req["tools"] = Value::Array(mapped);
}

/// Ordered reasoning effort levels from lowest to highest, including
/// Codex client-side extended modes (`ultra`, `persistent`) that upstream
/// Copilot models may not yet accept directly on the wire.
const EFFORT_RANK: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

fn effort_rank(effort: &str) -> Option<usize> {
    EFFORT_RANK
        .iter()
        .position(|e| e.eq_ignore_ascii_case(effort))
}

/// Normalizes `reasoning.effort` so Codex client-only modes (such as
/// `"persistent"` or `"ultra"`) fall back to the highest effort level the
/// upstream model actually advertises instead of failing with HTTP 400.
///
/// Leaves the request unchanged when `supported` is empty or the requested
/// effort is already supported by the upstream model.
pub fn adapt_reasoning_effort(req: &mut Value, supported: &[String]) {
    if supported.is_empty() {
        return;
    }
    let Some(requested) = req
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    if supported.iter().any(|s| s.eq_ignore_ascii_case(&requested)) {
        return;
    }

    // Prefer the highest supported level at or below the requested rank; if
    // the requested effort is unknown or lower than every supported level, pick
    // the highest supported level so high-effort modes never silently drop to
    // the minimum.
    let target = if let Some(req_rank) = effort_rank(&requested) {
        supported
            .iter()
            .filter_map(|s| effort_rank(s).map(|r| (r, s)))
            .filter(|(r, _)| *r <= req_rank)
            .max_by_key(|(r, _)| *r)
            .map(|(_, s)| s.as_str())
            .or_else(|| {
                supported
                    .iter()
                    .filter_map(|s| effort_rank(s).map(|r| (r, s)))
                    .min_by_key(|(r, _)| *r)
                    .map(|(_, s)| s.as_str())
            })
            .or_else(|| supported.last().map(String::as_str))
    } else {
        supported.last().map(String::as_str)
    };

    if let Some(fallback) = target {
        if let Some(reasoning) = req.get_mut("reasoning").and_then(Value::as_object_mut) {
            reasoning.insert("effort".to_string(), Value::String(fallback.to_string()));
        }
    }
}

/// Applies the full set of Codex `/responses` request adapters shared by both
/// HTTP `POST /v1/responses` and WebSocket `ws:/responses`.
pub fn adapt_request(req: &mut Value, supported_efforts: &[String]) {
    adapt_tools(req);
    if let Some(input) = req.get("input").and_then(|i| i.as_array()) {
        let trimmed = apply_compaction(input);
        req["input"] = Value::Array(trimmed);
    }
    // Copilot rejects this field outright: any value, including the tiers Codex
    // sends for Fast mode, answers 400 "service_tier is not supported". An
    // explicit null is accepted, so normalize rather than forward.
    req["service_tier"] = Value::Null;
    adapt_reasoning_effort(req, supported_efforts);
}

/// Trims everything before the latest `compaction` marker in the input array.
pub fn apply_compaction(input: &[Value]) -> Vec<Value> {
    for i in (0..input.len()).rev() {
        if input[i].get("type").and_then(|t| t.as_str()) == Some("compaction") {
            if i == 0 {
                return input.to_vec();
            }
            return input[i..].to_vec();
        }
    }
    input.to_vec()
}

/// Whether the last input item has an `assistant` role (used for `X-Initiator`).
pub fn is_agent_initiator(input: &Value) -> bool {
    let Some(arr) = input.as_array() else {
        return false;
    };
    let Some(last) = arr.last() else {
        return false;
    };
    if !last.is_object() {
        return false;
    }
    match last.get("role") {
        Some(Value::String(r)) => r.to_lowercase() == "assistant",
        Some(_) => false,
        None => true,
    }
}

/// Whether any input item contains an `input_image` block (vision request).
pub fn has_input_image(input: &Value) -> bool {
    let Some(arr) = input.as_array() else {
        return false;
    };
    for item in arr {
        if !item.is_object() {
            continue;
        }
        if item.get("type").and_then(|t| t.as_str()) == Some("input_image") {
            return true;
        }
        if let Some(content) = item.get("content").and_then(|c| c.as_array()) {
            if content
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("input_image"))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_trims() {
        let input = vec![json!({"x":1}), json!({"type":"compaction"}), json!({"y":2})];
        let out = apply_compaction(&input);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["type"], "compaction");
    }

    #[test]
    fn apply_patch_rewritten() {
        let mut req = json!({"tools": [{"type": "custom", "name": "apply_patch"}]});
        adapt_tools(&mut req);
        assert_eq!(req["tools"][0]["type"], "function");
        assert_eq!(req["tools"][0]["name"], "apply_patch");
    }

    #[test]
    fn unsupported_tools_stripped() {
        let mut req =
            json!({"tools": [{"type": "image_generation"}, {"type": "function", "name": "x"}]});
        adapt_tools(&mut req);
        assert_eq!(req["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn persistent_effort_falls_back_to_highest_supported() {
        let supported = vec![
            "low".into(),
            "medium".into(),
            "high".into(),
            "xhigh".into(),
            "max".into(),
        ];
        let mut req = json!({"reasoning": {"effort": "persistent"}});
        adapt_reasoning_effort(&mut req, &supported);
        assert_eq!(req["reasoning"]["effort"], "max");

        let xhigh_only = vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()];
        let mut req2 = json!({"reasoning": {"effort": "persistent"}});
        adapt_reasoning_effort(&mut req2, &xhigh_only);
        assert_eq!(req2["reasoning"]["effort"], "xhigh");

        let mut req3 = json!({"reasoning": {"effort": "ultra"}});
        adapt_reasoning_effort(&mut req3, &supported);
        assert_eq!(req3["reasoning"]["effort"], "max");
    }

    #[test]
    fn supported_effort_is_preserved_unchanged() {
        let supported = vec!["low".into(), "medium".into(), "high".into(), "max".into()];
        let mut req = json!({"reasoning": {"effort": "high"}});
        adapt_reasoning_effort(&mut req, &supported);
        assert_eq!(req["reasoning"]["effort"], "high");

        // Empty supported list leaves the request untouched.
        let mut req_empty = json!({"reasoning": {"effort": "persistent"}});
        adapt_reasoning_effort(&mut req_empty, &[]);
        assert_eq!(req_empty["reasoning"]["effort"], "persistent");
    }

    #[test]
    fn adapt_request_applies_all_codex_transforms() {
        let supported = vec!["low".into(), "medium".into(), "max".into()];
        let mut req = json!({
            "model": "gpt-6.3-astra",
            "service_tier": "priority",
            "reasoning": {"effort": "persistent"},
            "tools": [{"type": "custom", "name": "apply_patch"}, {"type": "image_generation"}],
            "input": [{"role": "user", "content": "old"}, {"type": "compaction"}, {"role": "user", "content": "new"}]
        });
        adapt_request(&mut req, &supported);
        assert!(req["service_tier"].is_null());
        assert_eq!(req["reasoning"]["effort"], "max");
        assert_eq!(req["tools"].as_array().unwrap().len(), 1);
        assert_eq!(req["tools"][0]["type"], "function");
        assert_eq!(req["input"].as_array().unwrap().len(), 2);
        assert_eq!(req["input"][0]["type"], "compaction");
    }
}
