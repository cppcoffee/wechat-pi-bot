use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

pub(crate) fn change(cwd: &Path, name: &str) -> Result<PathBuf> {
    directory_argument(cwd, name)
}

pub(crate) fn directory_argument(base: &Path, name: &str) -> Result<PathBuf> {
    let name = [('"', '"'), ('\'', '\''), ('\u{300a}', '\u{300b}')]
        .into_iter()
        .find_map(|(open, close)| name.strip_prefix(open)?.strip_suffix(close))
        .unwrap_or(name);
    ensure!(
        !name.is_empty() && !name.contains(['\n', '\r']),
        "Directory path must not be empty or contain a newline"
    );
    resolve_directory(base, Path::new(name))
}

pub(crate) fn resolve_directory(base: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty(),
        "Directory path must not be empty"
    );
    let path = complete(base, path)?
        .canonicalize()
        .context("Could not resolve the directory")?;
    ensure!(path.is_dir(), "Path is not a directory");
    ensure!(
        path.to_str().is_some(),
        "Directory path must be valid UTF-8"
    );
    Ok(path)
}

/// Resolves `path` against `base`, accepting a unique directory name prefix.
fn complete(base: &Path, path: &Path) -> Result<PathBuf> {
    let exact = base.join(path);
    if exact.exists() {
        return Ok(exact);
    }
    let prefix = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let parent = exact.parent().unwrap_or(base);
    let mut found = fs::read_dir(parent)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    ensure!(
        found.len() <= 1,
        "No unique directory starts with {prefix:?}"
    );
    Ok(found.pop().unwrap_or(exact))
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
            Ok((!kind.is_dir(), name.to_lowercase(), name))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_unstable();

    let mut reply = format!("{}\n", cwd.display());
    if entries.is_empty() {
        reply.push_str("(empty directory)");
    }
    for (_, _, name) in entries {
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
        fs::write(root.join("A.md"), "sample").unwrap();
        fs::write(root.join("b.md"), "sample").unwrap();
        assert!(
            list(&root)
                .unwrap()
                .ends_with("Project Files/\nA.md\nb.md\nREADME.md")
        );
        assert_eq!(change(&root, "Project Files").unwrap(), subdir);
        assert_eq!(change(&root, "\"Project Files\"").unwrap(), subdir);
        assert_eq!(change(&root, "Pro").unwrap(), subdir);
        fs::create_dir(root.join("Program")).unwrap();
        assert!(change(&root, "Pr").is_err());
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir(root.join("src-old")).unwrap();
        assert_eq!(change(&root, "src").unwrap(), root.join("src"));
        assert_eq!(change(&root, "src-o").unwrap(), root.join("src-old"));
        assert_eq!(change(&subdir, "..").unwrap(), root);
        let outer = tempfile::tempdir().unwrap();
        let outer = outer.path().canonicalize().unwrap();
        let nested = outer.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::create_dir(outer.join("wechat-one")).unwrap();
        fs::create_dir(outer.join("wechat-two")).unwrap();
        assert!(change(&nested, "../wechat-").is_err());
        assert_eq!(
            change(&nested, "../wechat-o").unwrap(),
            outer.join("wechat-one")
        );
        fs::create_dir(outer.join("wechat")).unwrap();
        assert_eq!(change(&nested, "../wechat").unwrap(), outer.join("wechat"));
        assert_eq!(
            change(&outer, "wechat-o/").unwrap(),
            outer.join("wechat-one")
        );
        assert!(list(&subdir).unwrap().contains("(empty directory)"));
        for name in ["", "README.md", "missing"] {
            assert!(change(&root, name).is_err());
        }
    }
}
