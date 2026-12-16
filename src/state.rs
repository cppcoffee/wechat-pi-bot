use std::{
    fs::{DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ilink::Credentials;

pub(crate) const STATE_DIR: &str = ".ilink";
const STATE_FILE: &str = ".ilink/state.json";

#[derive(Deserialize, Serialize)]
pub(crate) struct State {
    #[serde(flatten)]
    pub(crate) credentials: Credentials,
    pub(crate) pi_session: Uuid,
    pub(crate) cursor: String,
}

impl State {
    pub(crate) fn new(credentials: Credentials) -> Self {
        Self {
            credentials,
            pi_session: Uuid::new_v4(),
            cursor: String::new(),
        }
    }
}

pub(crate) fn lock() -> Result<File> {
    let dir = Path::new(STATE_DIR);
    let mut builder = DirBuilder::new();
    match builder.mode(0o700).create(dir) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("Could not create the .ilink directory"),
    }
    let metadata = dir.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        ".ilink must be a private directory (mode 0700)"
    );
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))?;
    lock.try_lock()
        .context("Could not lock .ilink. Make sure no other login or run command is active")?;
    Ok(lock)
}

pub(crate) fn load() -> Result<State> {
    let state: State = serde_json::from_reader(io::BufReader::new(
        File::open(STATE_FILE)
            .context("Could not read WeChat credentials. Run wechat-pi-bot login first")?,
    ))?;
    state.credentials.validate()?;
    Ok(state)
}

pub(crate) fn save(state: &State) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(STATE_DIR)?;
    serde_json::to_writer(file.as_file_mut(), state)?;
    file.as_file().sync_all()?;
    file.persist(STATE_FILE)
        .context("Could not save iLink state")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn state_keeps_the_existing_flat_json_format() {
        let json = json!({
            "base": "https://ilinkai.weixin.qq.com",
            "token": "test-token",
            "owner": "owner",
            "pi_session": "12345678-1234-4234-8234-123456789abc",
            "cursor": "last-batch",
        });
        let state: State = serde_json::from_value(json.clone()).unwrap();
        state.credentials.validate().unwrap();
        assert_eq!(serde_json::to_value(state).unwrap(), json);
    }
}
