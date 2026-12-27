//! Client for a streamable-HTTP code RAG server.
//!
//! The server speaks MCP at one URL. `search_code` and `index_directory` are
//! the tools the chat and the daemon MCP route forward. The URL comes from
//! config. This module does not name a host.

use serde_json::{json, Value};

pub fn initialize_body() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "xmeshd", "version": env!("CARGO_PKG_VERSION") }
        }
    })
}

pub fn initialized_body() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    })
}

pub fn search_body(query: &str, project: &str, top_k: u32) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "search_code",
            "arguments": {
                "query": query,
                "project_name": project,
                "top_k": top_k
            }
        }
    })
}

pub fn index_body(repo_path: &str, project: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "index_directory",
            "arguments": {
                "repo_path": repo_path,
                "project_name": project
            }
        }
    })
}

/// Pull the JSON-RPC object out of a plain JSON body or an SSE stream.
pub fn rpc_payload(body: &str) -> Option<Value> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).ok();
    }
    let mut found = None;
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            found = Some(value);
        }
    }
    found
}

pub fn tool_text(payload: &Value) -> String {
    if let Some(err) = payload.pointer("/error/message").and_then(Value::as_str) {
        return format!("code rag error: {err}");
    }
    let Some(content) = payload.pointer("/result/content").and_then(Value::as_array) else {
        return payload.to_string();
    };
    let mut out = String::new();
    for part in content {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    if out.is_empty() {
        payload.to_string()
    } else {
        out
    }
}

pub async fn call_tool(url: &str, body: &Value) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("mcp.code_rag_url is empty".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|err| err.to_string())?;
    let init = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&initialize_body())
        .send()
        .await
        .map_err(|err| err.to_string())?;
    if !init.status().is_success() {
        return Err(format!("code rag initialize returned {}", init.status()));
    }
    let session = init
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let init_text = init.text().await.map_err(|err| err.to_string())?;
    if rpc_payload(&init_text).is_none() {
        return Err("code rag initialize returned no JSON-RPC body".into());
    }
    let mut note = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&initialized_body());
    if !session.is_empty() {
        note = note.header("mcp-session-id", &session);
    }
    let _ = note.send().await;
    let mut call = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(body);
    if !session.is_empty() {
        call = call.header("mcp-session-id", &session);
    }
    let resp = call.send().await.map_err(|err| err.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("code rag call returned {}", resp.status()));
    }
    let text = resp.text().await.map_err(|err| err.to_string())?;
    let payload =
        rpc_payload(&text).ok_or_else(|| "code rag call returned no JSON-RPC body".to_string())?;
    Ok(tool_text(&payload))
}

pub async fn search(url: &str, query: &str, project: &str) -> Result<String, String> {
    call_tool(url, &search_body(query, project, 5)).await
}

pub async fn index(url: &str, repo_path: &str, project: &str) -> Result<String, String> {
    call_tool(url, &index_body(repo_path, project)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_and_index_name_the_rag_tools() {
        let search = search_body("parse header", "seabattle", 5);
        assert_eq!(search["params"]["name"], "search_code");
        assert_eq!(search["params"]["arguments"]["query"], "parse header");
        assert_eq!(search["params"]["arguments"]["project_name"], "seabattle");
        let index = index_body("repos/seabattle", "seabattle");
        assert_eq!(index["params"]["name"], "index_directory");
        assert_eq!(index["params"]["arguments"]["repo_path"], "repos/seabattle");
    }

    #[test]
    fn an_sse_frame_yields_the_tool_text() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"src/main.rs: parse\"}]}}\n\n";
        let payload = rpc_payload(body).expect("sse json");
        assert_eq!(tool_text(&payload), "src/main.rs: parse");
        let plain = rpc_payload("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}").unwrap();
        assert!(plain.get("result").is_some());
    }
}
