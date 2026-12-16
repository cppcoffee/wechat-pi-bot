use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ilink::Credentials;

pub(crate) const STATE_DIR: &str = ".wechat-pi-bot";
pub(crate) const LEGACY_STATE_DIR: &str = ".ilink";
const STATE_FILE: &str = "state.toml";
const LEGACY_STATE_FILE: &str = "state.json";

#[derive(Deserialize, Serialize)]
pub(crate) struct State {
    #[serde(flatten)]
    pub(crate) credentials: Credentials,
    pub(crate) pi_session: Uuid,
    pub(crate) cursor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) working_directory: Option<PathBuf>,
}

impl State {
    pub(crate) fn new(credentials: Credentials) -> Self {
        Self {
            credentials,
            pi_session: Uuid::new_v4(),
            cursor: String::new(),
            working_directory: None,
        }
    }
}

pub(crate) struct Lock {
    _file: File,
    pub(crate) migrated_entries: usize,
    pub(crate) leftover_entries: usize,
}

pub(crate) fn lock() -> Result<Lock> {
    let dir = Path::new(STATE_DIR);
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("Could not create the state directory"),
    }
    let metadata = dir.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "{STATE_DIR} must be a private directory (mode 0700)"
    );
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))?;
    file.try_lock().with_context(|| {
        format!("Could not lock {STATE_DIR}. Make sure no other login or run command is active")
    })?;

    let (migrated_entries, leftover_entries) =
        migrate_legacy_dir(Path::new(LEGACY_STATE_DIR), dir)?;
    Ok(Lock {
        _file: file,
        migrated_entries,
        leftover_entries,
    })
}

/// Moves state left by older releases into the current directory.
fn migrate_legacy_dir(from: &Path, to: &Path) -> Result<(usize, usize)> {
    if !from.exists() {
        return Ok((0, 0));
    }
    ensure!(
        from.symlink_metadata()?.is_dir(),
        "{} must be a private directory",
        from.display()
    );

    // Refuse to move state while an older bot still holds its lock.
    let legacy_lock = OpenOptions::new().write(true).open(from.join("lock"));
    let legacy_lock = match legacy_lock {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("Could not open the legacy lock"),
    };
    if let Some(file) = &legacy_lock {
        file.try_lock().with_context(|| {
            format!(
                "An older bot using {} is still running. Stop it before starting this version",
                from.display()
            )
        })?;
    }

    let mut moved = 0;
    let mut leftover = 0;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == "lock" {
            continue;
        }
        let target = to.join(entry.file_name());
        if target.exists() {
            leftover += 1;
            continue;
        }
        fs::rename(entry.path(), target)?;
        moved += 1;
    }
    drop(legacy_lock);

    let _ = fs::remove_file(from.join("lock"));
    match fs::remove_dir(from) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => (),
        Err(error) => return Err(error).context("Could not remove the legacy state directory"),
    }
    Ok((moved, leftover))
}

pub(crate) fn load() -> Result<State> {
    load_from(Path::new(STATE_DIR))
}

fn load_from(dir: &Path) -> Result<State> {
    let state = match fs::read_to_string(dir.join(STATE_FILE)) {
        Ok(contents) => toml::from_str::<State>(&contents)
            .map_err(|_| anyhow::anyhow!("Invalid state.toml. Run wechat-pi-bot login again"))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return migrate_legacy(dir),
        Err(error) => return Err(error).context("Could not read state.toml"),
    };
    state.credentials.validate()?;
    Ok(state)
}

fn migrate_legacy(dir: &Path) -> Result<State> {
    let path = dir.join(LEGACY_STATE_FILE);
    let file = File::open(&path)
        .context("Could not read WeChat credentials. Run wechat-pi-bot login first")?;
    let state: State = serde_json::from_reader(io::BufReader::new(file))
        .map_err(|_| anyhow::anyhow!("Invalid legacy state.json. Run wechat-pi-bot login again"))?;
    state.credentials.validate()?;
    save_to(dir, &state)?;
    if let Err(error) = fs::remove_file(path) {
        log::warn!("State migrated, but the legacy state.json could not be removed: {error}");
    } else {
        log::info!("Migrated WeChat state from JSON to TOML");
    }
    Ok(state)
}

pub(crate) fn save(state: &State) -> Result<()> {
    save_to(Path::new(STATE_DIR), state)
}

fn save_to(dir: &Path, state: &State) -> Result<()> {
    let text = toml::to_string(state).context("Could not serialize iLink state")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(dir.join(STATE_FILE))
        .context("Could not save iLink state")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn legacy_state() -> Value {
        json!({
            "base": "https://ilinkai.weixin.qq.com",
            "token": "test-token",
            "owner": "owner",
            "pi_session": "12345678-1234-4234-8234-123456789abc",
            "cursor": "last-batch",
        })
    }

    #[test]
    fn migrates_existing_credentials_cursor_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let legacy = path.join(LEGACY_STATE_FILE);
        fs::write(&legacy, legacy_state().to_string()).unwrap();

        let migrated = load_from(path).unwrap();
        assert_eq!(serde_json::to_value(migrated).unwrap(), legacy_state());
        assert!(!legacy.exists());

        let reloaded = load_from(path).unwrap();
        assert_eq!(serde_json::to_value(reloaded).unwrap(), legacy_state());
        assert_eq!(
            fs::metadata(path.join(STATE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }

    #[test]
    fn selected_working_directory_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut state: State = serde_json::from_value(legacy_state()).unwrap();
        let selected = dir.path().join("Pi workspace");
        state.working_directory = Some(selected.clone());
        save_to(dir.path(), &state).unwrap();

        let reloaded = load_from(dir.path()).unwrap();
        assert_eq!(reloaded.working_directory, Some(selected));
        assert_eq!(reloaded.pi_session, state.pi_session);
    }

    #[test]
    fn legacy_directory_is_migrated_without_overwriting_current_files() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join(LEGACY_STATE_DIR);
        let current = root.path().join(STATE_DIR);
        fs::create_dir(&legacy).unwrap();
        fs::create_dir(&current).unwrap();
        fs::write(current.join(STATE_FILE), "current").unwrap();
        fs::write(legacy.join(STATE_FILE), "legacy").unwrap();
        fs::create_dir(legacy.join("pi-agent-sessions")).unwrap();
        fs::write(legacy.join("pi-agent-sessions/record.jsonl"), "{}").unwrap();

        let (moved, leftover) = migrate_legacy_dir(&legacy, &current).unwrap();

        assert_eq!((moved, leftover), (1, 1));
        assert_eq!(
            fs::read_to_string(current.join(STATE_FILE)).unwrap(),
            "current"
        );
        assert!(current.join("pi-agent-sessions/record.jsonl").is_file());
        assert_eq!(
            fs::read_to_string(legacy.join(STATE_FILE)).unwrap(),
            "legacy"
        );
    }

    #[test]
    fn legacy_directory_is_removed_once_everything_is_moved() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join(LEGACY_STATE_DIR);
        let current = root.path().join(STATE_DIR);
        fs::create_dir(&legacy).unwrap();
        fs::create_dir(&current).unwrap();
        fs::write(legacy.join(STATE_FILE), "state").unwrap();
        fs::create_dir(legacy.join("pi-agent-sessions")).unwrap();

        let (moved, leftover) = migrate_legacy_dir(&legacy, &current).unwrap();

        assert_eq!((moved, leftover), (2, 0));
        assert!(!legacy.exists());
        assert!(current.join("pi-agent-sessions").is_dir());
    }

    #[test]
    fn corrupt_toml_does_not_replay_legacy_state_or_log_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let legacy = path.join(LEGACY_STATE_FILE);
        fs::write(&legacy, legacy_state().to_string()).unwrap();
        fs::write(path.join(STATE_FILE), "token = unquoted-secret").unwrap();

        let error = load_from(path).err().unwrap();
        assert!(error.to_string().contains("Invalid state.toml"));
        assert!(!format!("{error:#}").contains("unquoted-secret"));
        assert!(legacy.is_file());
    }
}
