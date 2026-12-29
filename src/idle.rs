//! Hub idle timer, quiet-mesh gate, and the durable peer registry.

use crate::orchestrate::HostLoad;
use crate::storage::Storage;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub const FRESH_MS: i64 = 12_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryRow {
    pub node_id: String,
    pub last_heartbeat_ms: i64,
    pub inflight: u32,
    pub stalled: bool,
    pub suspended: bool,
    pub last_operator_activity_ms: Option<u64>,
    pub payload: String,
}

#[derive(Debug)]
pub struct HubIdle {
    pub state_dir: PathBuf,
    pub registry_loaded: AtomicBool,
    pub persist_fault_latched: AtomicBool,
    pub boot_clean: AtomicBool,
    pub new_epoch: Mutex<u64>,
    pub fail_closed: Mutex<HashSet<String>>,
    pub loads_open: AtomicBool,
}

impl HubIdle {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            registry_loaded: AtomicBool::new(false),
            persist_fault_latched: AtomicBool::new(false),
            boot_clean: AtomicBool::new(false),
            new_epoch: Mutex::new(0),
            fail_closed: Mutex::new(HashSet::new()),
            loads_open: AtomicBool::new(false),
        }
    }

    pub fn loads_allowed(&self) -> bool {
        self.loads_open.load(Ordering::SeqCst) && self.registry_loaded.load(Ordering::SeqCst)
    }
}

pub fn state_dir_for(fallback_sqlite: &str) -> PathBuf {
    Path::new(fallback_sqlite)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn stamp_path(dir: &Path) -> PathBuf {
    dir.join("clean_shutdown.stamp")
}

pub fn marker_path(dir: &Path, node: &str) -> PathBuf {
    dir.join("degraded_peers")
        .join(format!("{}.flag", sanitize(node)))
}

fn sanitize(node: &str) -> String {
    node.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn fsync_dir(dir: &Path) -> Result<()> {
    let file = File::open(dir).with_context(|| format!("open {}", dir.display()))?;
    file.sync_all()?;
    Ok(())
}

fn write_synced(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(body.as_bytes())?;
    file.sync_all()?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

/// Read, unlink, and fsync the stamp. A present stamp that cannot be removed aborts.
pub fn take_stamp(dir: &Path) -> Result<Option<u64>> {
    fs::create_dir_all(dir)?;
    let path = stamp_path(dir);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).unwrap_or_default();
    let epoch = text
        .lines()
        .find_map(|line| line.strip_prefix("stamp_epoch="))
        .and_then(|v| v.trim().parse::<u64>().ok());
    if fs::remove_file(&path).is_err() {
        bail!("cannot unlink clean_shutdown.stamp");
    }
    fsync_dir(dir).context("fsync state directory after stamp unlink")?;
    Ok(epoch)
}

pub fn write_stamp(dir: &Path, epoch: u64) -> Result<()> {
    write_synced(&stamp_path(dir), &format!("stamp_epoch={epoch}\n"))
}

pub fn write_marker(dir: &Path, node: &str) -> Result<()> {
    write_synced(&marker_path(dir, node), node)
}

pub fn remove_marker(dir: &Path, node: &str) -> Result<()> {
    let path = marker_path(dir, node);
    if path.exists() {
        fs::remove_file(&path)?;
        if let Some(parent) = path.parent() {
            fsync_dir(parent)?;
        }
    }
    Ok(())
}

pub fn marker_nodes(dir: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let folder = dir.join("degraded_peers");
    let Ok(entries) = fs::read_dir(folder) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".flag") {
            out.insert(stem.to_string());
        }
    }
    out
}

pub async fn load_epoch(db: &Storage) -> Result<u64> {
    Ok(db.get_setting("boot_epoch").await?.parse().unwrap_or(0))
}

pub async fn commit_epoch(db: &Storage, epoch: u64) -> Result<()> {
    db.set_setting("boot_epoch", &epoch.to_string()).await
}

pub async fn persist_row(db: &Storage, load: &HostLoad) -> Result<()> {
    let payload = serde_json::to_string(load)?;
    db.upsert_peer_registry(&RegistryRow {
        node_id: load.node.clone(),
        last_heartbeat_ms: load.updated_ms,
        inflight: load.inflight,
        stalled: load.stalled,
        suspended: load.suspended,
        last_operator_activity_ms: load.last_operator_activity_ms,
        payload,
    })
    .await
}

pub async fn load_registry(db: &Storage) -> Result<Vec<HostLoad>> {
    let rows = db.list_peer_registry().await?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(load) = serde_json::from_str::<HostLoad>(&row.payload) {
            out.push(load);
        }
    }
    Ok(out)
}

pub fn apply_boot_rules(
    loads: &mut [HostLoad],
    boot_clean: bool,
    markers: &HashSet<String>,
) -> HashSet<String> {
    let mut closed = HashSet::new();
    for load in loads.iter_mut() {
        let marked = markers.contains(&sanitize(&load.node)) || markers.contains(&load.node);
        if !boot_clean || marked {
            if load.suspended {
                load.suspended = false;
            }
            closed.insert(load.node.clone());
        }
    }
    closed
}

pub fn safe_suspend(load: &HostLoad, now: i64, idle_threshold_secs: u64) -> bool {
    if !load.suspended || load.inflight != 0 || load.stalled {
        return false;
    }
    let Some(op) = load.last_operator_activity_ms else {
        return false;
    };
    now.saturating_sub(op as i64) > (idle_threshold_secs as i64) * 1000
}

pub fn peer_blocks_idle(
    load: &HostLoad,
    now: i64,
    idle_threshold_secs: u64,
    fail_closed: &HashSet<String>,
) -> bool {
    if fail_closed.contains(&load.node) {
        return true;
    }
    if load.last_operator_activity_ms.is_none() {
        return true;
    }
    let age = now.saturating_sub(load.updated_ms);
    if age <= FRESH_MS {
        return load.stalled || load.inflight > 0 || load.suspended;
    }
    if safe_suspend(load, now, idle_threshold_secs) {
        return false;
    }
    true
}

pub fn mesh_quiet(
    hub_graphs: u32,
    hub_inflight: u32,
    peers: &[HostLoad],
    now: i64,
    idle_threshold_secs: u64,
    fail_closed: &HashSet<String>,
    registry_loaded: bool,
    persist_fault: bool,
) -> bool {
    if !registry_loaded || persist_fault || hub_graphs > 0 || hub_inflight > 0 {
        return false;
    }
    let threshold_ms = (idle_threshold_secs as i64) * 1000;
    for peer in peers {
        if peer_blocks_idle(peer, now, idle_threshold_secs, fail_closed) {
            return false;
        }
        if let Some(op) = peer.last_operator_activity_ms {
            if now.saturating_sub(op as i64) <= threshold_ms {
                return false;
            }
        }
    }
    true
}

pub fn in_waking_hours(spec: &str, hour: u32, minute: u32) -> bool {
    let Some((start, end)) = spec.split_once('-') else {
        return true;
    };
    let parse = |text: &str| -> Option<u32> {
        let (h, m) = text.trim().split_once(':')?;
        Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?)
    };
    let Some(from) = parse(start) else {
        return true;
    };
    let Some(to) = parse(end) else {
        return true;
    };
    let now = hour * 60 + minute;
    if from <= to {
        now >= from && now < to
    } else {
        now >= from || now < to
    }
}

pub fn local_hm() -> (u32, u32) {
    let out = std::process::Command::new("date")
        .args(["+%H", "%M"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let mut parts = out.split_whitespace();
    let hour = parts.next().and_then(|v| v.parse().ok()).unwrap_or(12);
    let minute = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (hour, minute)
}

pub async fn boot_hub(
    idle: &HubIdle,
    db: &Storage,
    registry_ok: bool,
) -> Result<HashMap<String, HostLoad>> {
    idle.registry_loaded.store(false, Ordering::SeqCst);
    idle.loads_open.store(false, Ordering::SeqCst);
    let stamp = take_stamp(&idle.state_dir)?;
    if !registry_ok {
        idle.boot_clean.store(false, Ordering::SeqCst);
        return Ok(HashMap::new());
    }
    let stored = load_epoch(db).await?;
    let new_epoch = stored.saturating_add(1);
    if commit_epoch(db, new_epoch).await.is_err() {
        idle.persist_fault_latched.store(true, Ordering::SeqCst);
        idle.boot_clean.store(false, Ordering::SeqCst);
        return Ok(HashMap::new());
    }
    *idle.new_epoch.lock().unwrap_or_else(|e| e.into_inner()) = new_epoch;
    let clean = stamp == Some(stored);
    idle.boot_clean.store(clean, Ordering::SeqCst);
    let mut rows = match load_registry(db).await {
        Ok(rows) => rows,
        Err(_) => {
            idle.boot_clean.store(false, Ordering::SeqCst);
            return Ok(HashMap::new());
        }
    };
    let markers = marker_nodes(&idle.state_dir);
    let closed = apply_boot_rules(&mut rows, clean, &markers);
    *idle.fail_closed.lock().unwrap_or_else(|e| e.into_inner()) = closed;
    for row in &rows {
        persist_row(db, row).await?;
    }
    let mut map = HashMap::new();
    for row in rows {
        map.insert(row.node.clone(), row);
    }
    idle.registry_loaded.store(true, Ordering::SeqCst);
    idle.loads_open.store(true, Ordering::SeqCst);
    Ok(map)
}

pub async fn graceful_stamp(idle: &HubIdle) -> Result<()> {
    idle.loads_open.store(false, Ordering::SeqCst);
    if idle.persist_fault_latched.load(Ordering::SeqCst) {
        return Ok(());
    }
    if !marker_nodes(&idle.state_dir).is_empty() {
        return Ok(());
    }
    let epoch = *idle.new_epoch.lock().unwrap_or_else(|e| e.into_inner());
    write_stamp(&idle.state_dir, epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(node: &str, age_ms: i64, inflight: u32, suspended: bool, op: Option<u64>) -> HostLoad {
        let now = 1_000_000;
        HostLoad {
            node: node.into(),
            inflight,
            capacity: 4,
            models: Vec::new(),
            roles: Vec::new(),
            active: Vec::new(),
            progress_ms: now - age_ms,
            stalled: false,
            updated_ms: now - age_ms,
            exported: Vec::new(),
            exported_windows: std::collections::HashMap::new(),
            coordinator_priority: 0,
            coordinator_epoch: 0,
            suspended,
            last_operator_activity_ms: op,
            usage_rollups: Vec::new(),
        }
    }

    #[test]
    fn quiet_mesh_fails_closed_on_stale_busy_and_missing_clock() {
        let now = 1_000_000;
        let closed = HashSet::new();
        let idle = peer("a", 0, 0, false, Some(1));
        assert!(mesh_quiet(
            0,
            0,
            std::slice::from_ref(&idle),
            now,
            1,
            &closed,
            true,
            false
        ));
        let busy = peer("a", 0, 1, false, Some(1));
        assert!(!mesh_quiet(0, 0, &[busy], now, 1, &closed, true, false));
        let stale = peer("a", 20_000, 0, false, Some(1));
        assert!(!mesh_quiet(0, 0, &[stale], now, 1, &closed, true, false));
        let asleep = peer("a", 20_000, 0, true, Some(1));
        assert!(mesh_quiet(0, 0, &[asleep], now, 1, &closed, true, false));
        let missing = peer("a", 0, 0, false, None);
        assert!(!mesh_quiet(0, 0, &[missing], now, 1, &closed, true, false));
        assert!(!mesh_quiet(0, 0, &[idle], now, 1, &closed, false, false));
    }

    #[test]
    fn unclean_boot_strips_suspend_and_holds_the_peer() {
        let mut rows = vec![peer("a", 20_000, 0, true, Some(1))];
        let closed = apply_boot_rules(&mut rows, false, &HashSet::new());
        assert!(!rows[0].suspended);
        assert!(closed.contains("a"));
        let mut clean_rows = vec![peer("a", 20_000, 0, true, Some(1))];
        let kept = apply_boot_rules(&mut clean_rows, true, &HashSet::new());
        assert!(clean_rows[0].suspended);
        assert!(kept.is_empty());
    }

    #[test]
    fn stamp_round_trip_and_waking_hours() {
        let dir = std::env::temp_dir().join(format!("xmesh-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_stamp(&dir, 7).unwrap();
        assert_eq!(take_stamp(&dir).unwrap(), Some(7));
        assert_eq!(take_stamp(&dir).unwrap(), None);
        assert!(in_waking_hours("08:00-23:00", 9, 0));
        assert!(!in_waking_hours("08:00-23:00", 23, 0));
        let _ = fs::remove_dir_all(&dir);
    }
}
