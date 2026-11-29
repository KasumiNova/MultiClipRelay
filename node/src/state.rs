use anyhow::Context;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::paths::default_data_dir;

/// Atomically writes `bytes` to `path` via a unique sibling temp file and rename.
/// Prevents concurrent readers from ever observing truncated or partially written state files.
pub async fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let path = path.to_path_buf();
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || atomic_write_sync(&path, &bytes))
        .await
        .context("atomic_write join")?
}

pub fn atomic_write_sync(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create parent dir {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state");
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        file_name,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .with_context(|| format!("create temp file {}", tmp_path.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write temp file {}", tmp_path.display()))?;
        f.flush()
            .with_context(|| format!("flush temp file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(first_err) = std::fs::rename(&tmp_path, path) {
        // On Windows, rename over an existing file can fail with AlreadyExists/PermissionDenied;
        // remove target and retry once, propagating the retry error if it also fails.
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(path);
            match std::fs::rename(&tmp_path, path) {
                Ok(()) => return Ok(()),
                Err(retry_err) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(anyhow::Error::new(retry_err)).with_context(|| {
                        format!(
                            "rename {} -> {} after removing target (initial error: {})",
                            tmp_path.display(),
                            path.display(),
                            first_err
                        )
                    });
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(anyhow::Error::new(first_err))
                .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()));
        }
    }

    Ok(())
}

/// Resolves the stable path for `device_id`:
/// - When `--state-dir` is explicitly provided, keeps `device_id` inside that directory
///   to preserve multi-instance / test isolation.
/// - Otherwise persists under `default_data_dir()/device_id` so it survives reboots and
///   is not wiped with `$XDG_RUNTIME_DIR`.
pub fn device_id_path(explicit_state_dir: Option<&Path>) -> PathBuf {
    match explicit_state_dir {
        Some(dir) => dir.join("device_id"),
        None => default_data_dir().join("device_id"),
    }
}

/// Reads or creates a persistent, process-safe device ID.
///
/// Concurrency safety:
/// - On Unix, acquires a blocking exclusive `flock` on a sibling `.device_id.lock` file so
///   concurrently started services (`wl-watch` & `wl-apply`) always observe the exact same UUID.
/// - On non-Unix (Windows), competes via atomic `hard_link` (with `OpenOptions::create_new(true)`
///   fallback) and re-reads the winning file when `AlreadyExists` occurs.
/// - If `legacy_path` exists and the primary path does not yet exist, migrates the legacy ID.
pub async fn get_or_create_device_id(
    primary_path: &Path,
    legacy_path: Option<&Path>,
) -> anyhow::Result<String> {
    let primary = primary_path.to_path_buf();
    let legacy = legacy_path.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || get_or_create_device_id_sync(&primary, legacy.as_deref()))
        .await
        .context("get_or_create_device_id join")?
}

fn read_non_empty_id(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e))
            .with_context(|| format!("read device_id {}", path.display())),
    }
}

#[cfg(unix)]
pub fn acquire_blocking_flock(lock_path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;

    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create lock dir {}", parent.display()))?;
    }
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;

    loop {
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(lock_file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(anyhow::Error::new(err))
            .with_context(|| format!("flock {}", lock_path.display()));
    }
}

#[cfg(unix)]
fn get_or_create_device_id_sync(
    primary_path: &Path,
    legacy_path: Option<&Path>,
) -> anyhow::Result<String> {
    let parent = primary_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("device_id path has no parent: {}", primary_path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create device_id dir {}", parent.display()))?;

    // Blocking exclusive lock ensures concurrent startup (e.g. systemd starting wl-watch
    // and wl-apply in the same millisecond) serializes creation cleanly.
    let _lock = acquire_blocking_flock(&parent.join(".device_id.lock"))?;

    if let Some(existing) = read_non_empty_id(primary_path)? {
        return Ok(existing);
    }

    let legacy_id = match legacy_path.filter(|p| *p != primary_path) {
        Some(p) => read_non_empty_id(p).unwrap_or(None),
        None => None,
    };
    let id = legacy_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    atomic_write_sync(primary_path, id.as_bytes()).context("write device_id")?;
    Ok(id)
}

#[cfg(not(unix))]
fn get_or_create_device_id_sync(
    primary_path: &Path,
    legacy_path: Option<&Path>,
) -> anyhow::Result<String> {
    let parent = primary_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("device_id path has no parent: {}", primary_path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create device_id dir {}", parent.display()))?;

    if let Some(existing) = read_non_empty_id(primary_path)? {
        return Ok(existing);
    }

    let legacy_id = match legacy_path.filter(|p| *p != primary_path) {
        Some(p) => read_non_empty_id(p).unwrap_or(None),
        None => None,
    };
    let candidate = legacy_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let tmp_path = parent.join(format!(
        ".device_id.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp_path, candidate.as_bytes())
        .with_context(|| format!("write temp device_id {}", tmp_path.display()))?;

    // hard_link is atomic and fails with AlreadyExists if another process won the race.
    let res = match std::fs::hard_link(&tmp_path, primary_path) {
        Ok(()) => Ok(candidate),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            for _ in 0..20 {
                if let Some(existing) = read_non_empty_id(primary_path)? {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Ok(existing);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // Existing file remained empty (e.g. crash during previous write): heal atomically.
            atomic_write_sync(primary_path, candidate.as_bytes()).context("heal empty device_id")?;
            Ok(candidate)
        }
        Err(_) => {
            // Fallback on filesystems without hard_link support.
            match std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(primary_path)
            {
                Ok(mut f) => {
                    f.write_all(candidate.as_bytes()).context("write device_id")?;
                    f.flush().ok();
                    Ok(candidate)
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    for _ in 0..20 {
                        if let Some(existing) = read_non_empty_id(primary_path)? {
                            let _ = std::fs::remove_file(&tmp_path);
                            return Ok(existing);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    atomic_write_sync(primary_path, candidate.as_bytes())
                        .context("heal empty device_id")?;
                    Ok(candidate)
                }
                Err(e) => Err(anyhow::Error::new(e)).context("create device_id"),
            }
        }
    };
    let _ = std::fs::remove_file(&tmp_path);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_get_or_create_device_id_returns_identical_uuid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id_path = Arc::new(dir.path().join("device_id"));
        let threads = 16;
        let barrier = Arc::new(Barrier::new(threads));

        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let p = id_path.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                get_or_create_device_id_sync(&p, None).expect("get_or_create_device_id_sync")
            }));
        }

        let ids: Vec<String> = handles.into_iter().map(|h| h.join().expect("join")).collect();
        assert!(!ids[0].is_empty());
        for id in &ids[1..] {
            assert_eq!(id, &ids[0], "all concurrent callers must observe the same device_id");
        }
    }

    #[test]
    fn device_id_migrates_from_legacy_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = dir.path().join("legacy_device_id");
        let primary = dir.path().join("data").join("device_id");
        std::fs::write(&legacy, "legacy-uuid-1234\n").expect("write legacy");

        let id = get_or_create_device_id_sync(&primary, Some(&legacy)).expect("migrate");
        assert_eq!(id, "legacy-uuid-1234");
        assert_eq!(
            std::fs::read_to_string(&primary).expect("read primary").trim(),
            "legacy-uuid-1234"
        );
    }
}
