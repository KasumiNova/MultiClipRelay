use std::path::PathBuf;

use crate::state::{atomic_write, atomic_write_sync};

fn safe(s: &str) -> String {
    s.replace(['/', ';', '=', ' '], "_")
}

fn last_sent_path(state_dir: &PathBuf, room: &str, key: &str) -> PathBuf {
    // Keep it per-room so multiple rooms on the same machine don't interfere.
    state_dir.join(format!("lastsent_{}_{}", safe(room), safe(key)))
}

pub fn last_sent_get_sync(state_dir: &PathBuf, room: &str, key: &str) -> Option<String> {
    let p = last_sent_path(state_dir, room, key);
    let s = std::fs::read_to_string(&p).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

pub fn last_sent_set_sync(state_dir: &PathBuf, room: &str, key: &str, sha: &str) {
    let p = last_sent_path(state_dir, room, key);
    let content = format!("{}\n", sha);
    if let Err(e) = atomic_write_sync(&p, content.as_bytes()) {
        log::warn!("dedup: failed to write {}: {:#}", p.display(), e);
    }
}

/// Read the last sent sha for a given (room, key).
///
/// This is used by short-lived `wl-watch-hook` processes to avoid re-sending the
/// exact same clipboard payload when `wl-paste --watch` fires multiple times.
pub async fn last_sent_get(state_dir: &PathBuf, room: &str, key: &str) -> Option<String> {
    let p = last_sent_path(state_dir, room, key);
    let s = tokio::fs::read_to_string(&p).await.ok()?;
    let s = s.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Persist the last sent sha for a given (room, key) atomically.
pub async fn last_sent_set(state_dir: &PathBuf, room: &str, key: &str, sha: &str) {
    let p = last_sent_path(state_dir, room, key);
    let content = format!("{}\n", sha);
    if let Err(e) = atomic_write(&p, content.as_bytes()).await {
        log::warn!("dedup: failed to write {}: {:#}", p.display(), e);
    }
}
