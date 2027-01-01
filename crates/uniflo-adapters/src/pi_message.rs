//! Common Pi-family message envelopes and blocks. Usage and turn termination
//! are deliberately left to the originating decoder.
use serde_json::Value;
use uniflo_core::Cx;
use uniflo_core::util::{append_text_block, json_arg, str_of, string_of, text_of, ts};
use uniflo_schema::Body;

pub(crate) struct Reply {
    pub model: Option<String>,
    pub text_only: bool,
    pub ts: i64,
}

pub(crate) fn message(m: &Value, lid: &str, t: i64, cx: &mut Cx<'_, ()>) -> Option<Reply> {
    let t = if t > 0 { t } else { m.get("timestamp").and_then(ts).unwrap_or(0) };
    let content = m.get("content").unwrap_or(&Value::Null);
    match str_of(m, "role").unwrap_or("") {
        "user" => user(content, lid, t, cx),
        "assistant" => return Some(assistant(m, content, lid, t, cx)),
        "toolResult" => {
            cx.emit(
                lid,
                t,
                Body::ToolResult {
                    call_id: str_of(m, "toolCallId").unwrap_or("").to_owned(),
                    name: string_of(m, "toolName"),
                    output: text_of(content),
                    is_error: m.get("isError").and_then(Value::as_bool).unwrap_or(false),
                },
            );
        }
        "bashExecution" => {
            let text = format!("$ {}\n{}", str_of(m, "command").unwrap_or(""), str_of(m, "output").unwrap_or(""));
            cx.emit(lid, t, Body::System { subtype: "bash".into(), text });
        }
        role @ ("system" | "developer") => {
            cx.emit(lid, t, Body::System { subtype: role.to_owned(), text: text_of(content) });
        }
        "custom" => {
            // Extension context may be private. Only render explicitly visible text/image blocks,
            // never the surrounding details or the JSON fallback for an unexpected payload.
            let Some(subtype) = str_of(m, "customType").filter(|s| !s.is_empty()) else {
                cx.unknown("message.role=custom");
                return None;
            };
            match m.get("display").and_then(Value::as_bool) {
                Some(false) if custom_content(content) => {}
                Some(true) if custom_content(content) => {
                    let body = Body::System { subtype: subtype.to_owned(), text: text_of(content) };
                    if lid.is_empty() {
                        cx.emit_at(t, body);
                    } else {
                        cx.emit(lid, t, body);
                    }
                }
                _ => cx.unknown("message.role=custom"),
            }
        }
        role => cx.unknown(format!("message.role={role}")),
    }
    None
}

fn custom_content(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().all(|b| match str_of(b, "type") {
                Some("text") => str_of(b, "text").is_some(),
                Some("image") => b.get("text").is_none() && b.get("content").is_none(),
                _ => false,
            })
        })
}

fn user(content: &Value, lid: &str, t: i64, cx: &mut Cx<'_, ()>) {
    let mut text = String::new();
    if let Value::Array(blocks) = content {
        for (i, b) in blocks.iter().enumerate() {
            if str_of(b, "type") == Some("tool_result") {
                cx.emit(
                    format!("{lid}#{i}"),
                    t,
                    Body::ToolResult {
                        call_id: str_of(b, "tool_use_id").unwrap_or("").to_owned(),
                        name: None,
                        output: text_of(b.get("content").unwrap_or(&Value::Null)),
                        is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    },
                );
            } else {
                append_text_block(&mut text, b);
            }
        }
    } else {
        text = text_of(content);
    }
    if !text.is_empty() {
        let synthetic = text.starts_with("[Wait interrupted") || text.starts_with("<system-reminder>");
        cx.emit(lid.to_owned(), t, Body::UserMessage { text, synthetic });
    }
}

fn assistant(m: &Value, content: &Value, lid: &str, t: i64, cx: &mut Cx<'_, ()>) -> Reply {
    let model = string_of(m, "model");
    if let Some(model) = &model {
        cx.meta().model = Some(model.clone());
    }
    let mut calls = 0;
    let mut texts = 0;
    for (i, b) in content.as_array().map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
        let body = match str_of(b, "type").unwrap_or("") {
            "text" => {
                texts += 1;
                Body::AssistantMessage { text: str_of(b, "text").unwrap_or("").to_owned(), model: model.clone() }
            }
            "thinking" => Body::Reasoning { text: str_of(b, "thinking").unwrap_or("").to_owned() },
            "redactedThinking" | "redacted_thinking" => Body::Reasoning { text: "[redacted]".into() },
            "toolCall" | "tool_use" => {
                calls += 1;
                Body::ToolCall {
                    call_id: str_of(b, "id").unwrap_or("").to_owned(),
                    name: str_of(b, "name").unwrap_or("").to_owned(),
                    input: json_arg(b.get("arguments").or_else(|| b.get("input")).unwrap_or(&Value::Null)),
                }
            }
            other => {
                cx.unknown(format!("assistant.block={other}"));
                continue;
            }
        };
        cx.emit(format!("{lid}#{i}"), t, body);
    }
    Reply { model, text_only: calls == 0 && texts > 0, ts: t }
}
