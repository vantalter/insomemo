use crate::engine::State;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

pub struct Store {
    pub path: PathBuf,
    _lock: File,
}

/// The error for a state directory that another instance has open. `launch`
/// exits with a status of its own for it, so a service manager does not keep
/// restarting a copy that can only fail again.
pub const BUSY: &str = "Another insomemo instance owns this state directory";

/// An open error that names the file. The state files are opened without
/// following symbolic links, so a link gets an explanation rather than the
/// system's "Too many levels of symbolic links".
fn open_error(path: &Path, error: &std::io::Error) -> String {
    if error.raw_os_error() == Some(libc::ELOOP) {
        format!(
            "{}: is a symbolic link, but Insomemo keeps this file in the state directory itself; replace the link with the file it points to",
            path.display()
        )
    } else {
        format!("{}: {error}", path.display())
    }
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        let lock_path = dir.join("daemon.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|e| open_error(&lock_path, &e))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            return Err(if error.kind() == std::io::ErrorKind::WouldBlock {
                BUSY.into()
            } else {
                format!("Could not lock state directory: {error}")
            });
        }
        Ok(Self {
            path: dir.join("state.json"),
            _lock: lock,
        })
    }

    pub fn load(&self) -> Result<State, String> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(open_error(&self.path, &e)),
        };
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        let mut contents = String::new();
        file.take(1_048_577)
            .read_to_string(&mut contents)
            .map_err(|e| e.to_string())?;
        if contents.len() > 1_048_576 {
            return Err("State file exceeds 1 MiB; refusing to overwrite it".into());
        }
        let state: State = serde_json::from_str(&contents).map_err(|e| {
            format!(
                "Invalid state at {} (left untouched): {e}",
                self.path.display()
            )
        })?;
        if state.version != 1 {
            return Err(format!("Unsupported state version {}", state.version));
        }
        Ok(state)
    }

    pub fn save(&self, state: &State) -> Result<(), String> {
        let temporary = self.path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        // Include the trailing newline in the same limit enforced by load().
        if data.len() >= 1_048_576 {
            return Err("State exceeds 1 MiB; remove unused pins before saving. Existing state was preserved".into());
        }
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?;
            file.write_all(&data)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)?;
            File::open(self.path.parent().unwrap())?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.map_err(|e| format!("Could not save {}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    fn directory() -> PathBuf {
        std::env::temp_dir().join(format!(
            "insomemo-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }
    #[test]
    fn atomic_private_round_trip_and_single_instance() {
        let dir = directory();
        let store = Store::open(&dir).unwrap();
        // The exit status for a second copy depends on this exact error.
        assert_eq!(Store::open(&dir).err().as_deref(), Some(BUSY));
        let state = State {
            default_layout: Some("ua".into()),
            ..State::default()
        };
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap().default_layout.as_deref(), Some("ua"));
        assert_eq!(
            fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!store.path.with_extension("json.tmp").exists());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn oversized_save_preserves_last_loadable_state() {
        let dir = directory();
        let store = Store::open(&dir).unwrap();
        let mut state = State::default();
        store.save(&state).unwrap();
        let original = fs::read(&store.path).unwrap();
        state.pins.insert("app".into(), "x".repeat(1_048_576));
        assert!(store.save(&state).unwrap_err().contains("exceeds 1 MiB"));
        assert_eq!(fs::read(&store.path).unwrap(), original);
        assert!(store.load().unwrap().pins.is_empty());
        assert!(!store.path.with_extension("json.tmp").exists());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_symlinked_state_file_is_refused_with_an_explanation() {
        let dir = directory();
        let store = Store::open(&dir).unwrap();
        let target = dir.join("elsewhere.json");
        fs::write(&target, r#"{"version":1,"entries":{}}"#).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&target, &store.path).unwrap();
        let error = store.load().unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
        assert!(error.contains("state.json"), "{error}");
        // The file behind the link is not followed, so its mode is untouched.
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_symlinked_lock_file_is_refused_with_an_explanation() {
        let dir = directory();
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("daemon.lock")).unwrap();
        let error = Store::open(&dir)
            .err()
            .expect("a symlinked lock is refused");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(error.contains("daemon.lock"), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_state_is_preserved() {
        let dir = directory();
        let store = Store::open(&dir).unwrap();
        fs::write(&store.path, "broken").unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read_to_string(&store.path).unwrap(), "broken");
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
