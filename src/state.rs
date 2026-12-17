use std::{
    collections::VecDeque,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ilink::Credentials;

pub(crate) const STATE_DIR: &str = ".wechat-pi-bot";
const STATE_FILE: &str = "state.toml";

#[derive(Deserialize, Serialize)]
pub(crate) struct State {
    #[serde(flatten)]
    pub(crate) credentials: Credentials,
    pub(crate) pi_session: Uuid,
    pub(crate) cursor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) working_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(crate) inbox: VecDeque<Delivery>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(crate) outbox: VecDeque<Outgoing>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Outgoing {
    pub(crate) id: Uuid,
    pub(crate) context: String,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) restart: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Delivery {
    pub(crate) id: Uuid,
    pub(crate) context: String,
    pub(crate) text: String,
    pub(crate) phase: Phase,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", content = "answer", rename_all = "snake_case")]
pub(crate) enum Phase {
    Queued,
    Running,
    Reply(String),
}

impl State {
    pub(crate) fn new(credentials: Credentials) -> Self {
        Self {
            credentials,
            pi_session: Uuid::new_v4(),
            cursor: String::new(),
            working_directory: None,
            inbox: VecDeque::new(),
            outbox: VecDeque::new(),
        }
    }
}

pub(crate) struct Lock {
    _file: File,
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
    Ok(Lock { _file: file })
}

pub(crate) fn load() -> Result<State> {
    load_from(Path::new(STATE_DIR))
}

fn load_from(dir: &Path) -> Result<State> {
    let path = dir.join(STATE_FILE);
    let metadata = fs::symlink_metadata(&path)
        .context("Could not read WeChat credentials. Run wechat-pi-bot login first")?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o077 == 0,
        "{STATE_FILE} must be a private file owned by the current user. Run wechat-pi-bot login again"
    );
    let contents = fs::read_to_string(&path)
        .context("Could not read WeChat credentials. Run wechat-pi-bot login first")?;
    // Older builds stored plain TOML; keep reading it and rewrite encoded on next save.
    let decoded = STANDARD
        .decode(contents.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let state = toml::from_str::<State>(decoded.as_deref().unwrap_or(&contents))
        .map_err(|_| anyhow::anyhow!("Invalid state.toml. Run wechat-pi-bot login again"))?;
    state.credentials.validate()?;
    Ok(state)
}

#[derive(Debug)]
pub(crate) struct SaveError(anyhow::Error);

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Could not persist bot state: {:#}", self.0)
    }
}

impl std::error::Error for SaveError {}

pub(crate) fn save(state: &State) -> Result<()> {
    save_to(Path::new(STATE_DIR), state).map_err(|error| SaveError(error).into())
}

fn save_to(dir: &Path, state: &State) -> Result<()> {
    let text = toml::to_string(state).context("Could not serialize iLink state")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(STANDARD.encode(text).as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(dir.join(STATE_FILE))
        .context("Could not save iLink state")?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn sample_state() -> Value {
        json!({
            "base": "https://ilinkai.weixin.qq.com",
            "token": "test-token",
            "owner": "owner",
            "pi_session": "12345678-1234-4234-8234-123456789abc",
            "cursor": "last-batch",
        })
    }

    #[test]
    fn selected_working_directory_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut state: State = serde_json::from_value(sample_state()).unwrap();
        let selected = dir.path().join("Pi workspace");
        state.working_directory = Some(selected.clone());
        save_to(dir.path(), &state).unwrap();

        let reloaded = load_from(dir.path()).unwrap();
        assert_eq!(reloaded.working_directory, Some(selected));
        assert_eq!(reloaded.pi_session, state.pi_session);
    }

    #[test]
    fn state_file_is_not_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let state: State = serde_json::from_value(sample_state()).unwrap();
        save_to(dir.path(), &state).unwrap();
        let contents = fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(!contents.contains("test-token"));
        assert!(!contents.contains("token"));
        assert!(load_from(dir.path()).is_ok());
    }

    #[test]
    fn corrupt_toml_does_not_log_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let file = path.join(STATE_FILE);
        fs::write(&file, "token = unquoted-secret").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        let error = load_from(path).err().unwrap();
        assert!(error.to_string().contains("Invalid state.toml"));
        assert!(!format!("{error:#}").contains("unquoted-secret"));
    }

    #[test]
    fn permissive_or_symlinked_state_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let state: State = serde_json::from_value(sample_state()).unwrap();
        save_to(dir.path(), &state).unwrap();
        let path = dir.path().join(STATE_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_from(dir.path()).is_err());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link_dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&path, link_dir.path().join(STATE_FILE)).unwrap();
        assert!(load_from(link_dir.path()).is_err());
    }

    #[test]
    fn missing_state_asks_for_a_new_login() {
        let dir = tempfile::tempdir().unwrap();
        let error = load_from(dir.path()).err().unwrap();
        assert!(format!("{error:#}").contains("login"));
    }
}
