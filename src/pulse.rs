//! Live chat meters for the status bar.
//!
//! Token counts come from the provider usage block when the stream has one.
//! Otherwise the daemon estimates four characters per token. Hardware is
//! sampled on the machine that runs the model.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Four characters is the estimate used when a provider sends no usage block.
pub fn estimate_tokens(text: &str) -> u32 {
    let chars = text.chars().count() as u32;
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4)
    }
}

pub fn fill_pct(used: u32, window: u32) -> u32 {
    if window == 0 {
        0
    } else {
        ((used as u64 * 100) / window as u64).min(100) as u32
    }
}

/// Green through 70%, yellow through 85%, red above that.
pub fn fill_tone(pct: u32) -> &'static str {
    if pct > 85 {
        "red"
    } else if pct >= 70 {
        "yellow"
    } else {
        "green"
    }
}

pub fn tokens_per_sec(tokens: u32, nanos: u64) -> f64 {
    if tokens == 0 || nanos == 0 {
        0.0
    } else {
        tokens as f64 / (nanos as f64 / 1_000_000_000.0)
    }
}

#[allow(dead_code)]
pub fn format_tokens(n: u32) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

#[allow(dead_code)]
pub fn format_clock(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    format!("{:02}m {:02}s", secs / 60, secs % 60)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub thought_tokens: u32,
    pub cached_tokens: u32,
    pub prompt_eval_ns: u64,
    pub eval_ns: u64,
}

impl Usage {
    pub fn cache_hit_pct(&self) -> Option<u32> {
        if self.prompt_tokens == 0 || self.cached_tokens == 0 {
            None
        } else {
            Some(((self.cached_tokens as u64 * 100) / self.prompt_tokens as u64).min(100) as u32)
        }
    }
}

/// OpenAI `usage`, including `prompt_tokens_details.cached_tokens` and
/// `completion_tokens_details.reasoning_tokens`.
pub fn usage_from_openai(v: &Value) -> Option<Usage> {
    let usage = v.get("usage")?;
    if usage.is_null() {
        return None;
    }
    let prompt = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let completion = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    if prompt == 0 && completion == 0 {
        return None;
    }
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let thought = usage
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    Some(Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        thought_tokens: thought,
        cached_tokens: cached,
        prompt_eval_ns: 0,
        eval_ns: 0,
    })
}

/// Gemini `usageMetadata`. Cached prefill defaults to 0.
pub fn usage_from_gemini(v: &Value) -> Option<Usage> {
    let counts = crate::usage::usage_from_gemini(v)?;
    Some(Usage {
        prompt_tokens: counts.prompt_tokens as u32,
        completion_tokens: counts.completion_tokens as u32,
        thought_tokens: 0,
        cached_tokens: counts.cached_prefill_tokens as u32,
        prompt_eval_ns: 0,
        eval_ns: 0,
    })
}

/// Native Ollama final line: counts and durations in nanoseconds.
pub fn usage_from_ollama(v: &Value) -> Option<Usage> {
    if !v.get("done").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let prompt = v
        .get("prompt_eval_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let completion = v.get("eval_count").and_then(Value::as_u64).unwrap_or(0) as u32;
    if prompt == 0 && completion == 0 {
        return None;
    }
    Some(Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        thought_tokens: 0,
        cached_tokens: 0,
        prompt_eval_ns: v
            .get("prompt_eval_duration")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        eval_ns: v.get("eval_duration").and_then(Value::as_u64).unwrap_or(0),
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatPulse {
    pub channel: String,
    pub thread: String,
    pub awaiting: bool,
    pub model: String,
    pub role: String,
    pub stage: String,
    pub round: u32,
    pub max_rounds: u32,
    pub turn: u32,
    pub debate_started_ms: i64,
    pub turn_started_ms: i64,
    pub thought: String,
    pub text: String,
    pub sys_tokens: u32,
    pub history_tokens: u32,
    pub last_tokens: u32,
    pub window_tokens: u32,
    pub compactions: u32,
    pub compacted_tokens: u32,
    pub think_tokens: u32,
    pub out_tokens: u32,
    pub prefill_tps: f64,
    pub gen_tps: f64,
    pub effort: String,
    pub cache_hit: Option<u32>,
    pub updated_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_decode_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_busy: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_waiting: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_kv: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_gpu_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_gpu_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_effort: Option<String>,
    #[serde(default)]
    pub stream_usage: bool,
    #[serde(default)]
    pub saw_token: bool,
    #[serde(default)]
    pub saw_busy: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BackendStatus {
    pub model: Option<String>,
    pub window: Option<u32>,
    pub decode_tps: Option<f64>,
    pub busy: Option<u32>,
    pub waiting: Option<u32>,
    pub kv: Option<u32>,
    pub gpu_used: Option<u64>,
    pub gpu_total: Option<u64>,
    pub max_seq: Option<u32>,
    pub effort: Option<String>,
}

fn num_u32(value: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| n as u32)
    })
}

fn num_f64(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_f64).filter(|n| *n > 0.0))
}

/// Copy only the numeric and short label fields DR-78 allows.
pub fn parse_backend_status(value: &Value) -> BackendStatus {
    let model = ["model", "model_id", "loaded_model"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() < 120)
        .map(str::to_string);
    BackendStatus {
        model,
        window: num_u32(
            value,
            &[
                "context_window",
                "context_length",
                "max_model_len",
                "max_seq",
            ],
        ),
        decode_tps: num_f64(value, &["last_decode_tok_s", "decode_tok_s"]),
        busy: value
            .get("busy_slots")
            .or_else(|| value.get("slots_busy"))
            .and_then(Value::as_u64)
            .map(|n| n as u32),
        waiting: value
            .get("waiting")
            .or_else(|| value.get("waiting_requests"))
            .and_then(Value::as_u64)
            .map(|n| n as u32),
        kv: num_u32(value, &["kv_size", "kv_tokens", "cached_tokens"]),
        gpu_used: value
            .get("gpu_memory_used")
            .or_else(|| value.get("gpu_used"))
            .and_then(Value::as_u64),
        gpu_total: value
            .get("gpu_memory_total")
            .or_else(|| value.get("gpu_total"))
            .and_then(Value::as_u64),
        max_seq: num_u32(value, &["max_seq"]),
        effort: ["effort", "reasoning_effort"].iter().find_map(|key| {
            value.get(*key).and_then(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && text.len() < 32)
                    .map(str::to_string)
                    .or_else(|| item.as_f64().filter(|n| *n > 0.0).map(|n| n.to_string()))
            })
        }),
    }
}

pub fn apply_backend(pulse: &mut ChatPulse, status: &BackendStatus) {
    pulse.backend_model = status.model.clone();
    pulse.backend_window = status.window.or(status.max_seq);
    pulse.backend_decode_tps = status.decode_tps;
    pulse.backend_busy = status.busy;
    pulse.backend_waiting = status.waiting;
    pulse.backend_kv = status.kv;
    pulse.backend_gpu_used = status.gpu_used;
    pulse.backend_gpu_total = status.gpu_total;
    pulse.backend_effort = status.effort.clone();
    if status.busy.unwrap_or(0) > 0 {
        pulse.saw_busy = true;
    }
    if !pulse.stream_usage && pulse.saw_token && pulse.saw_busy && pulse.gen_tps == 0.0 {
        if let Some(tps) = status.decode_tps {
            pulse.gen_tps = tps;
        }
    }
}

impl ChatPulse {
    pub fn used_tokens(&self) -> u32 {
        self.sys_tokens
            .saturating_add(self.history_tokens)
            .saturating_add(self.last_tokens)
    }
}

#[derive(Default)]
pub struct Board {
    chats: Mutex<HashMap<String, ChatPulse>>,
    hardware: Mutex<Option<(Instant, Hardware)>>,
}

fn chat_key(channel: &str, thread: &str) -> String {
    format!("{channel}\n{thread}")
}

impl Board {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, channel: &str, thread: &str) -> Option<ChatPulse> {
        self.chats
            .lock()
            .ok()
            .and_then(|guard| guard.get(&chat_key(channel, thread)).cloned())
    }

    pub fn touch<F>(&self, channel: &str, thread: &str, edit: F)
    where
        F: FnOnce(&mut ChatPulse),
    {
        if let Ok(mut guard) = self.chats.lock() {
            let slot = guard
                .entry(chat_key(channel, thread))
                .or_insert_with(|| ChatPulse {
                    channel: channel.to_string(),
                    thread: thread.to_string(),
                    ..ChatPulse::default()
                });
            edit(slot);
        }
    }

    pub fn hardware(&self) -> Hardware {
        if let Ok(guard) = self.hardware.lock() {
            if let Some((at, sample)) = guard.as_ref() {
                if at.elapsed() < Duration::from_secs(4) {
                    return sample.clone();
                }
            }
        }
        let sample = sample_hardware();
        if let Ok(mut guard) = self.hardware.lock() {
            *guard = Some((Instant::now(), sample.clone()));
        }
        sample
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hardware {
    pub vram_used_mb: u64,
    pub vram_total_mb: u64,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub cpu_pct: Option<u32>,
    pub gpu_pct: Option<u32>,
    pub shared: bool,
    pub processor: String,
}

pub fn sample_hardware() -> Hardware {
    let (ram_used_mb, ram_total_mb) = read_ram();
    let mut sample = Hardware {
        ram_used_mb,
        ram_total_mb,
        ..Hardware::default()
    };
    if let Some((used, total, gpu)) = read_nvidia() {
        sample.vram_used_mb = used;
        sample.vram_total_mb = total;
        sample.gpu_pct = gpu;
    } else if intel_gpu_present() {
        // Shared system memory. The VRAM counters follow RAM.
        sample.shared = true;
        sample.vram_used_mb = ram_used_mb;
        sample.vram_total_mb = ram_total_mb;
    }
    if let Some((cpu, gpu, label)) = read_ollama_ps() {
        sample.cpu_pct = cpu;
        sample.gpu_pct = gpu.or(sample.gpu_pct);
        sample.processor = label;
    }
    sample
}

fn read_ram() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = parse_kb(rest);
        }
    }
    let used = total.saturating_sub(avail);
    (used / 1024, total / 1024)
}

fn parse_kb(rest: &str) -> u64 {
    rest.split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn read_nvidia() -> Option<(u64, u64, Option<u32>)> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.used,memory.total,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let mut parts = line.split(',').map(str::trim);
    let used = parts.next()?.parse().ok()?;
    let total = parts.next()?.parse().ok()?;
    let gpu = parts.next().and_then(|n| n.parse().ok());
    Some((used, total, gpu))
}

fn intel_gpu_present() -> bool {
    let Ok(dir) = std::fs::read_dir("/sys/class/drm") else {
        return false;
    };
    for entry in dir.flatten() {
        let vendor = entry.path().join("device/vendor");
        if let Ok(text) = std::fs::read_to_string(vendor) {
            if text.trim() == "0x8086" {
                return true;
            }
        }
    }
    false
}

fn read_ollama_ps() -> Option<(Option<u32>, Option<u32>, String)> {
    let out = std::process::Command::new("ollama")
        .arg("ps")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ollama_ps(&String::from_utf8_lossy(&out.stdout))
}

/// `ollama ps` PROCESSOR is `100% GPU` or `37%/63% CPU/GPU`.
pub fn parse_ollama_ps(text: &str) -> Option<(Option<u32>, Option<u32>, String)> {
    for line in text.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(split) = line.find("%/") {
            let left = crate::text::until(line, split)
                .rsplit(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("");
            let cpu = left.trim_end_matches('%').parse().ok();
            let rest = crate::text::from(line, split + 2);
            let gpu = rest.split('%').next().and_then(|n| n.trim().parse().ok());
            return Some((cpu, gpu, line.to_string()));
        }
        if line.contains("100% GPU") {
            return Some((Some(0), Some(100), "100% GPU".into()));
        }
        if line.contains("100% CPU") {
            return Some((Some(100), Some(0), "100% CPU".into()));
        }
    }
    None
}

pub fn window_for(model: &str, num_ctx: Option<u32>) -> u32 {
    if let Some(n) = num_ctx.filter(|n| *n > 0) {
        return n;
    }
    if model.to_ascii_lowercase().contains("gemini") {
        65_536
    } else {
        8_192
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn context_fill_turns_yellow_then_red() {
        assert_eq!(fill_tone(fill_pct(41200, 65500)), "green");
        assert_eq!(fill_tone(70), "yellow");
        assert_eq!(fill_tone(85), "yellow");
        assert_eq!(fill_tone(86), "red");
        assert_eq!(format_tokens(11400), "11.4k");
        assert_eq!(format_clock(134_000), "02m 14s");
    }

    #[test]
    fn openai_usage_reads_cache_and_reasoning_tokens() {
        let v = json!({
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_tokens_details": { "cached_tokens": 910 },
                "completion_tokens_details": { "reasoning_tokens": 150 }
            }
        });
        let usage = usage_from_openai(&v).unwrap();
        assert_eq!(usage.cached_tokens, 910);
        assert_eq!(usage.thought_tokens, 150);
    }

    #[test]
    fn idle_backend_decode_does_not_fill_gen_tps() {
        let status = parse_backend_status(&json!({
            "model": "coder",
            "max_seq": 52224,
            "last_decode_tok_s": 36.2,
            "busy_slots": 0,
            "cached_tokens": 9000,
            "effort": "high"
        }));
        let mut pulse = ChatPulse::default();
        apply_backend(&mut pulse, &status);
        assert_eq!(pulse.gen_tps, 0.0);
        assert!(pulse.cache_hit.is_none());
        assert_eq!(pulse.backend_window, Some(52224));
        assert_eq!(pulse.backend_effort.as_deref(), Some("high"));
        pulse.saw_token = true;
        pulse.saw_busy = true;
        apply_backend(
            &mut pulse,
            &BackendStatus {
                decode_tps: Some(36.2),
                busy: Some(1),
                ..BackendStatus::default()
            },
        );
        assert!((pulse.gen_tps - 36.2).abs() < 0.01);
        pulse.stream_usage = true;
        pulse.gen_tps = 12.0;
        apply_backend(
            &mut pulse,
            &BackendStatus {
                decode_tps: Some(36.2),
                busy: Some(1),
                ..BackendStatus::default()
            },
        );
        assert!((pulse.gen_tps - 12.0).abs() < 0.01);
    }

    #[test]
    fn ollama_done_line_carries_prefill_and_eval() {
        let v = json!({
            "done": true,
            "prompt_eval_count": 112,
            "prompt_eval_duration": 1_000_000_000u64,
            "eval_count": 83,
            "eval_duration": 20_000_000_000u64
        });
        let usage = usage_from_ollama(&v).unwrap();
        assert!((tokens_per_sec(usage.prompt_tokens, usage.prompt_eval_ns) - 112.0).abs() < 0.01);
        assert!((tokens_per_sec(usage.completion_tokens, usage.eval_ns) - 4.15).abs() < 0.01);
    }

    #[test]
    fn ollama_ps_reads_a_cpu_gpu_split() {
        let text = "NAME ID SIZE PROCESSOR UNTIL\nmesh 1 4GB 37%/63% CPU/GPU 4m\n";
        let (cpu, gpu, _) = parse_ollama_ps(text).unwrap();
        assert_eq!(cpu, Some(37));
        assert_eq!(gpu, Some(63));
        let full = "NAME ID SIZE PROCESSOR UNTIL\nmesh 1 4GB 100% GPU 4m\n";
        assert_eq!(parse_ollama_ps(full).unwrap().1, Some(100));
    }
}
