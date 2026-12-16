use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

pub(crate) fn change(cwd: &Path, name: &str) -> Result<PathBuf> {
    let name = [('"', '"'), ('\'', '\''), ('\u{300a}', '\u{300b}')]
        .into_iter()
        .find_map(|(open, close)| name.strip_prefix(open)?.strip_suffix(close))
        .unwrap_or(name);
    ensure!(
        !name.is_empty() && !name.contains(['\n', '\r']),
        "Usage: /cd <directory>"
    );
    resolve_directory(cwd, Path::new(name))
}

pub(crate) fn resolve_directory(base: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty(),
        "Directory path must not be empty"
    );
    let path = base
        .join(path)
        .canonicalize()
        .context("Could not resolve the directory")?;
    ensure!(path.is_dir(), "Path is not a directory");
    ensure!(
        path.to_str().is_some(),
        "Directory path must be valid UTF-8"
    );
    Ok(path)
}

pub(crate) fn list(cwd: &Path) -> Result<String> {
    let mut entries = fs::read_dir(cwd)?
        .map(|entry| {
            let entry = entry?;
            let kind = entry.file_type()?;
            let suffix = if kind.is_dir() {
                "/"
            } else if kind.is_symlink() {
                "@"
            } else {
                ""
            };
            let name = format!(
                "{}{suffix}",
                entry.file_name().to_string_lossy().escape_debug()
            );
            Ok((!kind.is_dir(), name))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_unstable();

    let mut reply = format!("{}\n", cwd.display());
    if entries.is_empty() {
        reply.push_str("(empty directory)");
    }
    for (_, name) in entries {
        reply.push('\n');
        reply.push_str(&name);
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_navigation_lists_entries_and_rejects_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let subdir = root.join("Project Files");
        fs::create_dir(&subdir).unwrap();
        fs::write(root.join("README.md"), "sample").unwrap();
        assert!(list(&root).unwrap().ends_with("Project Files/\nREADME.md"));
        assert_eq!(change(&root, "Project Files").unwrap(), subdir);
        assert_eq!(change(&root, "\"Project Files\"").unwrap(), subdir);
        assert_eq!(change(&subdir, "..").unwrap(), root);
        assert!(list(&subdir).unwrap().contains("(empty directory)"));
        for name in ["", "README.md", "missing"] {
            assert!(change(&root, name).is_err());
        }
    }
}
