//! In-process event bus for `GET /api/events`.
//!
//! Frames stay in a short journal so a reconnect with `Last-Event-ID` can
//! catch up. The bus is local to this daemon.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::sync::broadcast;

const JOURNAL: usize = 256;

#[derive(Clone, Debug, Serialize)]
pub struct Frame {
    pub event_seq: u64,
    pub kind: String,
    pub payload: serde_json::Value,
}

pub struct Bus {
    seq: AtomicU64,
    journal: Mutex<VecDeque<Frame>>,
    tx: broadcast::Sender<Frame>,
}

impl Bus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            seq: AtomicU64::new(0),
            journal: Mutex::new(VecDeque::new()),
            tx,
        }
    }

    pub fn emit(&self, kind: &str, payload: serde_json::Value) -> Frame {
        let event_seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let frame = Frame {
            event_seq,
            kind: kind.to_string(),
            payload,
        };
        if let Ok(mut journal) = self.journal.lock() {
            journal.push_back(frame.clone());
            while journal.len() > JOURNAL {
                journal.pop_front();
            }
        }
        let _ = self.tx.send(frame.clone());
        frame
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.tx.subscribe()
    }

    pub fn replay_after(&self, last_id: u64) -> Vec<Frame> {
        self.journal
            .lock()
            .map(|journal| {
                journal
                    .iter()
                    .filter(|frame| frame.event_seq > last_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_returns_frames_after_the_last_id() {
        let bus = Bus::new();
        bus.emit("message.created", serde_json::json!({"seq": 1}));
        bus.emit("debate.round", serde_json::json!({"round": 2}));
        let missed = bus.replay_after(1);
        assert_eq!(missed.len(), 1);
        assert_eq!(missed[0].kind, "debate.round");
        assert_eq!(missed[0].event_seq, 2);
    }
}
