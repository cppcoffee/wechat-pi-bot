use std::{
    fs::DirBuilder,
    io::{self, IsTerminal},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use flexi_logger::{Age, Cleanup, Criterion, Duplicate, FileSpec, Logger, LoggerHandle, Naming};

use crate::config::LogConfig;

const LOG_NAME: &str = "wechat-pi-bot";

pub(crate) fn start(config: &LogConfig) -> Result<LoggerHandle> {
    let uid = rustix::process::geteuid().as_raw();
    let dir = match &config.directory {
        Some(dir) => dir.clone(),
        None => default_log_dir()?,
    };
    ensure_private_dir(&dir, uid)?;
    let duplicate = if std::io::stderr().is_terminal() {
        Duplicate::Info
    } else {
        Duplicate::None
    };
    let handle = Logger::try_with_str("off,wechat_pi_bot=info")?
        .log_to_file(
            FileSpec::default()
                .directory(dir)
                .basename(LOG_NAME)
                .suppress_timestamp(),
        )
        .duplicate_to_stderr(duplicate)
        .append()
        .rotate(
            Criterion::AgeOrSize(Age::Day, config.max_size_bytes()?),
            Naming::Timestamps,
            Cleanup::KeepForDays(config.retain_days),
        )
        .start()
        .context("Could not initialize the bot run log")?;

    // Rotation is triggered by writes, including on days with no incoming messages.
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            log::info!("Bot is running");
        }
    });
    Ok(handle)
}

fn default_log_dir() -> Result<PathBuf> {
    let home = || {
        std::env::home_dir()
            .context("Could not determine the home directory; set log.directory in config.toml")
    };
    let parent = if cfg!(target_os = "macos") {
        home()?.join("Library/Logs")
    } else if let Some(state_home) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        state_home
    } else {
        home()?.join(".local/state")
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&parent)
        .with_context(|| {
            format!(
                "Could not create log parent directory: {}",
                parent.display()
            )
        })?;
    Ok(parent.join(LOG_NAME))
}

fn ensure_private_dir(path: &Path, uid: u32) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("Could not create the bot log directory"),
    }
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "Bot log directory must be private and owned by the current user: {}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn log_directory_must_be_private_and_not_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let dir = root.path().join("private");
        ensure_private_dir(&dir, uid).unwrap();
        ensure_private_dir(&dir, uid).unwrap();

        let shared = root.path().join("shared");
        fs::create_dir(&shared).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&shared, uid).is_err());

        let link = root.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(ensure_private_dir(&link, uid).is_err());
    }
}
