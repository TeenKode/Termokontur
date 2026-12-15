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
    #[cfg(unix)]
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Busy(BUSY_MESSAGE.to_owned()));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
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

pub fn pause_for_update(db_path: &Path) -> Result<(), Busy> {
    let _admission = acquire_lock(db_path, "admission.lock", true, Duration::ZERO)?;
    if is_update_paused(db_path) {
        return Err(Busy(BUSY_MESSAGE.to_owned()));
    }
    let marker = gate_path(db_path, "update-paused");
    #[cfg(unix)]
    if fs::symlink_metadata(&marker).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Busy(BUSY_MESSAGE.to_owned()));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&marker)
        .map(|_| ())
        .map_err(|_| Busy(BUSY_MESSAGE.to_owned()))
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

    #[test]
    fn pause_for_update_creates_marker_and_blocks_second_pause() {
        let dir = std::env::temp_dir().join(format!(
            "tk_gate_pause_fn_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");

        pause_for_update(&db).unwrap();
        assert!(is_update_paused(&db));
        let marker = gate_path(&db, "update-paused");
        assert!(marker.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Second pause_for_update must return Busy
        assert!(pause_for_update(&db).is_err());
        // Activity is blocked while paused, exclusive(paused_update=true) is allowed
        assert!(activity(&db).is_err());
        let ex = exclusive(&db, true).unwrap();
        drop(ex);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_for_locks_and_pause_marker() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "tk_gate_symlink_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        let target = dir.join("victim.txt");
        fs::write(&target, b"untouched").unwrap();

        let admission_lock = gate_path(&db, "admission.lock");
        symlink(&target, &admission_lock).unwrap();
        assert!(activity(&db).is_err());
        assert!(startup(&db).is_err());
        assert!(pause_for_update(&db).is_err());
        fs::remove_file(&admission_lock).unwrap();

        let pause_marker = gate_path(&db, "update-paused");
        symlink(&target, &pause_marker).unwrap();
        assert!(pause_for_update(&db).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");

        let _ = fs::remove_dir_all(&dir);
    }
}
