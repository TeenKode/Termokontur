//! Cross-process write gate coordinating live requests, maintenance, and backup restores.
use std::{
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant},
};

pub const BUSY_MESSAGE: &str = "Идёт обслуживание базы. Повторите запрос через несколько секунд.";

#[derive(Debug, Clone)]
pub struct Busy(pub String);

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Busy {}

pub struct LockGuard {
    _file: File,
}

pub struct ActivityGuard {
    _writers: LockGuard,
}

pub struct ExclusiveGuard {
    _admission: LockGuard,
    _writers: LockGuard,
}

fn gate_path(db_path: &Path, suffix: &str) -> PathBuf {
    let name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("termokontur.sqlite3");
    db_path.with_file_name(format!("{name}.{suffix}"))
}

pub fn is_update_paused(db_path: &Path) -> bool {
    if gate_path(db_path, "update-paused").exists() {
        return true;
    }
    let status = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("update-status.json");
    let Ok(raw) = fs::read(status) else {
        return false;
    };
    if raw.len() > 8192 {
        return false;
    }
    let Ok(record) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return false;
    };
    record.get("state").and_then(|v| v.as_str()) == Some("installing")
        && matches!(
            record.get("phase").and_then(|v| v.as_str()),
            Some("switching" | "verifying" | "finishing")
        )
}

fn acquire_lock(db_path: &Path, suffix: &str, exclusive: bool, timeout: Duration) -> Result<LockGuard, Busy> {
    let path = gate_path(db_path, suffix);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| Busy(BUSY_MESSAGE.to_owned()))?;

    let deadline = Instant::now() + timeout;
    loop {
        let locked = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match locked {
            Ok(()) => return Ok(LockGuard { _file: file }),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(Busy(BUSY_MESSAGE.to_owned()));
                }
                sleep(Duration::from_millis(50));
            }
            Err(fs::TryLockError::Error(_)) => return Err(Busy(BUSY_MESSAGE.to_owned())),
        }
    }
}

pub fn startup(db_path: &Path) -> Result<LockGuard, Busy> {
    acquire_lock(db_path, "admission.lock", false, Duration::from_secs(60))
}

pub fn activity(db_path: &Path) -> Result<ActivityGuard, Busy> {
    let _admission = acquire_lock(db_path, "admission.lock", false, Duration::ZERO)?;
    if is_update_paused(db_path) {
        return Err(Busy(BUSY_MESSAGE.to_owned()));
    }
    let writers = acquire_lock(db_path, "writers.lock", false, Duration::ZERO)?;
    Ok(ActivityGuard { _writers: writers })
}

pub fn exclusive(db_path: &Path, paused_update: bool) -> Result<ExclusiveGuard, Busy> {
    let admission = acquire_lock(db_path, "admission.lock", true, Duration::ZERO)?;
    let allowed = if paused_update {
        gate_path(db_path, "update-paused").is_file()
    } else {
        !is_update_paused(db_path)
    };
    if !allowed {
        return Err(Busy(BUSY_MESSAGE.to_owned()));
    }
    let timeout = Duration::from_secs(if paused_update { 5 } else { 60 });
    let writers = acquire_lock(db_path, "writers.lock", true, timeout)?;
    Ok(ExclusiveGuard {
        _admission: admission,
        _writers: writers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_and_exclusive_locks_coordinate() {
        let dir = std::env::temp_dir().join(format!("tk_gate_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");

        {
            let a1 = activity(&db).unwrap();
            let a2 = activity(&db).unwrap();
            assert!(exclusive(&db, false).is_err());
            drop(a1);
            drop(a2);
        }

        let ex = exclusive(&db, false).unwrap();
        assert!(activity(&db).is_err());
        drop(ex);

        assert!(activity(&db).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_paused_flag_blocks_activity() {
        let dir = std::env::temp_dir().join(format!("tk_gate_pause_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");

        assert!(!is_update_paused(&db));
        fs::write(gate_path(&db, "update-paused"), b"1").unwrap();
        assert!(is_update_paused(&db));
        assert!(activity(&db).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
