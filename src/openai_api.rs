//! OpenAI-compatible JSON for the daemon's own `/v1` routes.
//!
//! The shapes follow the public chat, completions, embeddings, and models
//! responses. Callers that already speak that API can point at this daemon.

use serde_json::{json, Value};

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn api_error(message: &str, kind: &str, code: &str) -> Value {
    json!({
        "error": {
            "message": message,
            "type": kind,
            "param": Value::Null,
            "code": code
        }
    })
}

pub fn model_object(id: &str, created: i64) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": created,
        "owned_by": "xmeshd"
    })
}

pub fn model_list(ids: &[String], created: i64) -> Value {
    let data: Vec<Value> = ids.iter().map(|id| model_object(id, created)).collect();
    json!({ "object": "list", "data": data })
}

pub fn chat_completion(id: &str, model: &str, content: &str, created: i64) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
    })
}

pub fn chat_chunk(
    id: &str,
    model: &str,
    delta: &str,
    role: bool,
    finish: Option<&str>,
    created: i64,
) -> Value {
    let mut piece = json!({});
    if role {
        piece["role"] = json!("assistant");
    }
    if !delta.is_empty() || finish.is_none() {
        piece["content"] = json!(delta);
    }
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": piece,
            "finish_reason": finish
        }]
    })
}

pub fn completion(id: &str, model: &str, text: &str, created: i64) -> Value {
    json!({
        "id": id,
        "object": "text_completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "text": text,
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
    })
}

pub fn embedding_list(model: &str, vectors: &[Vec<f32>]) -> Value {
    let data: Vec<Value> = vectors
        .iter()
        .enumerate()
        .map(|(index, embedding)| {
            json!({
                "object": "embedding",
                "index": index,
                "embedding": embedding
            })
        })
        .collect();
    json!({
        "object": "list",
        "data": data,
        "model": model,
        "usage": { "prompt_tokens": 0, "total_tokens": 0 }
    })
}

/// Text of one chat message. A string stays as it is. An array of parts
/// keeps the `text` fields, which is what a client sends for a mixed message.
pub fn message_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        } else if let Some(text) = part.as_str() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

pub fn prompt_texts(prompt: &Value) -> Vec<String> {
    if let Some(text) = prompt.as_str() {
        return vec![text.to_string()];
    }
    if let Some(items) = prompt.as_array() {
        return items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect();
    }
    Vec::new()
}

pub fn embed_inputs(input: &Value) -> Vec<String> {
    prompt_texts(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_list_is_an_openai_list() {
        let body = model_list(&["local/coder".into(), "hub/review".into()], 10);
        assert_eq!(body["object"], "list");
        assert_eq!(body["data"][0]["id"], "local/coder");
        assert_eq!(body["data"][0]["object"], "model");
        assert_eq!(body["data"][1]["owned_by"], "xmeshd");
        let one = model_object("local/coder", 10);
        assert_eq!(one["object"], "model");
        assert_eq!(one["id"], "local/coder");
    }

    #[test]
    fn chat_and_completion_carry_the_requested_model() {
        let chat = chat_completion("chatcmpl-1", "local/coder", "fn main() {}", 11);
        assert_eq!(chat["object"], "chat.completion");
        assert_eq!(chat["model"], "local/coder");
        assert_eq!(chat["choices"][0]["message"]["role"], "assistant");
        assert_eq!(chat["choices"][0]["message"]["content"], "fn main() {}");
        assert_eq!(chat["choices"][0]["finish_reason"], "stop");
        let chunk = chat_chunk("chatcmpl-1", "local/coder", "fn", true, None, 11);
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert_eq!(chunk["choices"][0]["delta"]["content"], "fn");
        let done = chat_chunk("chatcmpl-1", "local/coder", "", false, Some("stop"), 11);
        assert_eq!(done["choices"][0]["finish_reason"], "stop");
        let text = completion("cmpl-1", "local/coder", "ok", 11);
        assert_eq!(text["object"], "text_completion");
        assert_eq!(text["choices"][0]["text"], "ok");
    }

    #[test]
    fn embeddings_and_errors_keep_the_openai_shape() {
        let body = embedding_list("lab-embed", &[vec![0.5, 0.25]]);
        assert_eq!(body["object"], "list");
        assert_eq!(body["data"][0]["object"], "embedding");
        assert_eq!(body["data"][0]["embedding"][1], 0.25);
        assert_eq!(body["model"], "lab-embed");
        let err = api_error("no such model", "invalid_request_error", "model_not_found");
        assert_eq!(err["error"]["message"], "no such model");
        assert_eq!(err["error"]["type"], "invalid_request_error");
        assert_eq!(err["error"]["code"], "model_not_found");
    }

    #[test]
    fn message_parts_and_prompt_arrays_become_text() {
        let parts = json!([
            {"type": "text", "text": "read this"},
            {"type": "text", "text": "then that"}
        ]);
        assert_eq!(message_text(&parts), "read this\nthen that");
        assert_eq!(message_text(&json!("plain")), "plain");
        assert_eq!(prompt_texts(&json!(["a", "b"])), vec!["a", "b"]);
        assert_eq!(embed_inputs(&json!("one")), vec!["one"]);
    }
}
