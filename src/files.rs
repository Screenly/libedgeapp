//! Where an Edge App's files come from, and the one place that turns an
//! attacker-authored relative path into a file we are willing to open.
//!
//! Two layouts exist today:
//!
//! * **File tree** (players: Octo-Avenger, Anthias). `playlist.json` carries a
//!   `file_tree` mapping the name the page requests (`index.html`,
//!   `js/app.js`) to a content-addressed blob under a shared apps directory.
//! * **Directory** (Screenly CLI `edge-app run`). The app's source directory is
//!   served as-is, minus whatever the app's `.ignore` file excludes.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use regex::RegexSet;

use crate::Error;

/// Replaces CR/LF so a request path or `file_tree` value cannot forge a log line.
pub(crate) fn for_log(s: &str) -> String {
    s.replace('\n', "\\n").replace('\r', "\\r")
}

/// A directory that served files must stay inside.
#[derive(Clone, Debug)]
pub struct AppRoot {
    path: PathBuf,
}

impl AppRoot {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Joins `relative` onto the root and returns the canonical path, but only
    /// when it names an existing regular file strictly inside the root.
    ///
    /// Canonical resolution (rather than a textual `..` check) also catches a
    /// symlink inside the root that points outside it. Callers must open the
    /// path this returns rather than re-joining their own copy, so the check
    /// and the open cannot resolve to two different files.
    ///
    /// The root is canonicalised on every call on purpose: on a player that has
    /// never synced, the apps directory does not exist yet when the server
    /// starts.
    pub fn resolve(&self, relative: &str) -> Option<PathBuf> {
        let root = match self.path.canonicalize() {
            Ok(root) => root,
            Err(_) => {
                tracing::error!(
                    "Refusing {}: the edge app directory {} does not exist",
                    for_log(relative),
                    self.path.display()
                );
                return None;
            }
        };

        // An absolute value would replace the root in `join`; canonicalisation
        // would then catch it, but there is no reason to even try.
        if Path::new(relative).is_absolute() {
            tracing::error!("Refusing absolute path {}", for_log(relative));
            return None;
        }

        let resolved = match root.join(relative).canonicalize() {
            Ok(resolved) => resolved,
            Err(_) => {
                tracing::warn!("Refusing {}: no such file", for_log(relative));
                return None;
            }
        };

        // `Path::starts_with` compares whole components, so `/apps-evil` does
        // not pass for a root of `/apps`. The root itself is not a file.
        if resolved == root || !resolved.starts_with(&root) {
            tracing::error!(
                "Refusing {}: it resolves to {}, outside the edge app directory {}",
                for_log(relative),
                resolved.display(),
                root.display()
            );
            return None;
        }

        if !resolved.is_file() {
            tracing::warn!("Refusing {}: not a regular file", for_log(relative));
            return None;
        }

        Some(resolved)
    }
}

/// `.ignore` rules of an Edge App directory. Moved verbatim from the Screenly
/// CLI (`commands::ignorer`) so the dev server and `edge-app deploy` agree on
/// what belongs to an app.
#[derive(Clone, Debug)]
pub struct Ignorer {
    ignores: RegexSet,
}

impl Ignorer {
    /// Reads `<dir>/.ignore` if present; no file means nothing is ignored.
    pub fn from_dir(dir: &Path) -> Result<Self, Error> {
        let ignore_path = dir.join(".ignore");
        let content = if ignore_path.exists() {
            std::fs::read_to_string(&ignore_path)?
        } else {
            String::new()
        };
        Self::from_rules(&content)
    }

    pub fn from_rules(content: &str) -> Result<Self, Error> {
        let mut patterns = Vec::new();
        for line in content.lines() {
            let pattern = line.trim();
            if pattern.is_empty() {
                continue;
            }
            if pattern.ends_with('/') {
                patterns.push(format!("^{}.*$", regex::escape(pattern)));
            } else if pattern.contains('*') {
                // Escape everything, then turn the escaped `*` back into a
                // wildcard. Escaping only `.` (as the CLI did) let `+`, `(`,
                // `?` etc. act as regex syntax, so `file(1)*.txt` never
                // matched the file it names.
                let converted = regex::escape(pattern).replace(r"\*", ".*");
                patterns.push(format!("^{converted}$"));
            } else {
                patterns.push(format!("^{}$", regex::escape(pattern)));
            }
        }
        Ok(Self {
            ignores: RegexSet::new(&patterns)?,
        })
    }

    /// `relative` is relative to the app directory.
    pub fn is_ignored(&self, relative: &str) -> bool {
        self.ignores.is_match(relative)
    }
}

/// Where a served app's files come from.
#[derive(Clone, Debug)]
pub enum AppSource {
    /// Request name → path relative to `root` (player layout).
    FileTree {
        root: AppRoot,
        tree: BTreeMap<String, String>,
    },
    /// Serve `root` directly, honouring `.ignore` (CLI dev layout).
    Directory { root: AppRoot, ignorer: Ignorer },
}

impl AppSource {
    pub fn file_tree(root: impl Into<PathBuf>, tree: BTreeMap<String, String>) -> Self {
        Self::FileTree {
            root: AppRoot::new(root),
            tree,
        }
    }

    pub fn directory(root: impl Into<PathBuf>) -> Result<Self, Error> {
        let root = root.into();
        let ignorer = Ignorer::from_dir(&root)?;
        Ok(Self::Directory {
            root: AppRoot::new(root),
            ignorer,
        })
    }

    /// Maps a request name (already stripped of `/edge/<id>/`) to a file on
    /// disk, or `None` when it must 404.
    pub fn lookup(&self, name: &str) -> Option<PathBuf> {
        match self {
            Self::FileTree { root, tree } => {
                let Some(relative) = tree.get(name) else {
                    tracing::info!("File {} not present in the file tree", for_log(name));
                    return None;
                };
                root.resolve(relative)
            }
            Self::Directory { root, ignorer } => {
                let name = if name.is_empty() || name.ends_with('/') {
                    format!("{name}index.html")
                } else {
                    name.to_owned()
                };
                // Normalise before the ignore check so `./secret.txt` cannot
                // sidestep a `secret.txt` rule.
                let normalised = normalise(&name)?;
                if ignorer.is_ignored(&normalised) {
                    return None;
                }
                let resolved = root.resolve(&normalised)?;
                // Check again by what the name resolves to, so a symlink to an
                // ignored file cannot serve it under another name.
                let canonical_root = root.path().canonicalize().ok()?;
                let target = resolved.strip_prefix(&canonical_root).ok()?;
                let target = target.to_str()?.replace(std::path::MAIN_SEPARATOR, "/");
                if ignorer.is_ignored(&target) {
                    tracing::warn!(
                        "Refusing {}: it resolves to an ignored file",
                        for_log(name.as_str())
                    );
                    return None;
                }
                Some(resolved)
            }
        }
    }

    /// Raw `file_tree` value for `name`, if this is a file-tree source.
    pub fn tree_entry(&self, name: &str) -> Option<&str> {
        match self {
            Self::FileTree { tree, .. } => tree.get(name).map(String::as_str),
            Self::Directory { .. } => None,
        }
    }

    pub fn root(&self) -> &AppRoot {
        match self {
            Self::FileTree { root, .. } | Self::Directory { root, .. } => root,
        }
    }
}

/// Drops `.` components and rejects `..`/absolute paths outright.
fn normalise(name: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// True when every `file_tree` value resolves to a file inside `root`. Players
/// use this before serving to detect an incomplete download.
pub fn assets_exist<'a>(root: &AppRoot, values: impl IntoIterator<Item = &'a str>) -> bool {
    values.into_iter().all(|v| root.resolve(v).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn resolves_a_file_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("blob"), "hi").unwrap();
        let root = AppRoot::new(dir.path());
        assert!(root.resolve("blob").is_some());
    }

    #[test]
    fn refuses_parent_escape() {
        let base = tempfile::tempdir().unwrap();
        let apps = base.path().join("apps");
        fs::create_dir(&apps).unwrap();
        fs::write(base.path().join("secret"), "x").unwrap();
        assert!(AppRoot::new(&apps).resolve("../secret").is_none());
    }

    #[test]
    fn refuses_sibling_sharing_the_prefix() {
        let base = tempfile::tempdir().unwrap();
        fs::create_dir(base.path().join("apps")).unwrap();
        fs::create_dir(base.path().join("apps-evil")).unwrap();
        fs::write(base.path().join("apps-evil/f"), "x").unwrap();
        assert!(AppRoot::new(base.path().join("apps"))
            .resolve("../apps-evil/f")
            .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_out_of_the_root() {
        let base = tempfile::tempdir().unwrap();
        let apps = base.path().join("apps");
        fs::create_dir(&apps).unwrap();
        fs::write(base.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(base.path().join("secret"), apps.join("link")).unwrap();
        assert!(AppRoot::new(&apps).resolve("link").is_none());
    }

    #[test]
    fn refuses_when_root_is_missing() {
        let base = tempfile::tempdir().unwrap();
        assert!(AppRoot::new(base.path().join("nope"))
            .resolve("f")
            .is_none());
    }

    #[test]
    fn refuses_the_root_itself_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let root = AppRoot::new(dir.path());
        assert!(root.resolve(".").is_none());
        assert!(root.resolve("sub").is_none());
    }

    #[test]
    fn refuses_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f"), "x").unwrap();
        let abs = dir.path().join("f");
        assert!(AppRoot::new(dir.path())
            .resolve(abs.to_str().unwrap())
            .is_none());
    }

    #[test]
    fn file_tree_only_serves_listed_names() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("abc"), "<html>").unwrap();
        fs::write(dir.path().join("other"), "x").unwrap();
        let src = AppSource::file_tree(dir.path(), tree(&[("index.html", "abc")]));
        assert!(src.lookup("index.html").is_some());
        assert!(src.lookup("other").is_none());
    }

    #[test]
    fn directory_honours_ignore_and_defaults_to_index() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "<html>").unwrap();
        fs::write(dir.path().join("secret.txt"), "x").unwrap();
        fs::create_dir(dir.path().join("node_modules")).unwrap();
        fs::write(dir.path().join("node_modules/a.js"), "x").unwrap();
        fs::write(dir.path().join(".ignore"), "secret.txt\nnode_modules/\n").unwrap();
        let src = AppSource::directory(dir.path()).unwrap();
        assert!(src.lookup("").is_some());
        assert!(src.lookup("index.html").is_some());
        assert!(src.lookup("secret.txt").is_none());
        assert!(src.lookup("./secret.txt").is_none());
        assert!(src.lookup("node_modules/a.js").is_none());
        assert!(src.lookup("../x").is_none());
    }

    #[test]
    fn ignorer_wildcards() {
        let ig = Ignorer::from_rules("*.log\n\n").unwrap();
        assert!(ig.is_ignored("debug.log"));
        assert!(!ig.is_ignored("index.html"));
        // A blank line must not ignore everything (CLI #321).
        assert!(!Ignorer::from_rules("\n").unwrap().is_ignored("index.html"));
    }

    #[test]
    fn ignorer_treats_regex_metacharacters_literally() {
        let ig = Ignorer::from_rules("file(1)*.txt\na+b*\nwhat?.md").unwrap();
        assert!(ig.is_ignored("file(1) copy.txt"));
        assert!(!ig.is_ignored("file1.txt"));
        assert!(ig.is_ignored("a+b.js"));
        assert!(!ig.is_ignored("aab.x"));
        assert!(ig.is_ignored("what?.md"));
        assert!(!ig.is_ignored("whats.md"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_refuses_symlink_to_an_ignored_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("secret.txt"), "x").unwrap();
        fs::write(dir.path().join(".ignore"), "secret.txt\n").unwrap();
        std::os::unix::fs::symlink("secret.txt", dir.path().join("innocent.txt")).unwrap();
        fs::write(dir.path().join("ok.txt"), "x").unwrap();
        std::os::unix::fs::symlink("ok.txt", dir.path().join("alias.txt")).unwrap();
        let src = AppSource::directory(dir.path()).unwrap();
        assert!(src.lookup("innocent.txt").is_none());
        assert!(src.lookup("alias.txt").is_some());
    }

    #[test]
    fn assets_exist_checks_every_value() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "x").unwrap();
        let root = AppRoot::new(dir.path());
        assert!(assets_exist(&root, ["a"]));
        assert!(!assets_exist(&root, ["a", "b"]));
        assert!(!assets_exist(&root, ["."]));
    }

    #[test]
    fn for_log_escapes_newlines() {
        assert_eq!(for_log("a\nb\rc"), "a\\nb\\rc");
    }
}
