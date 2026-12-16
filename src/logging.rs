use std::{
    fs::DirBuilder,
    io::{self, IsTerminal},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use flexi_logger::{Age, Cleanup, Criterion, Duplicate, FileSpec, Logger, LoggerHandle, Naming};

pub(crate) fn start() -> Result<LoggerHandle> {
    let uid = rustix::process::geteuid().as_raw();
    let dir = Path::new("/tmp").join(format!("wechat-pi-bot-{uid}"));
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
                .basename("wechat-pi-bot")
                .suppress_timestamp(),
        )
        .duplicate_to_stderr(duplicate)
        .append()
        .rotate(
            Criterion::Age(Age::Day),
            Naming::Timestamps,
            Cleanup::KeepForDays(7),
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
