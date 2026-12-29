//! Workspace identity: canonical repository path -> stable ID and names.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

pub const GUEST_ROOT: &str = "/workspace";

/// Host paths that no workspace or mount may expose.
#[derive(Debug, Clone, Default)]
pub struct Protected {
    /// Must not be shared as a whole; directories below it are fine.
    pub home: PathBuf,
    /// Must not be shared at all, not even in part.
    pub private: Vec<PathBuf>,
}

impl Protected {
    /// Returns the path that sharing the canonical `shared` would expose.
    pub fn exposed_by(&self, shared: &Path) -> Option<PathBuf> {
        let canonical = |path: &PathBuf| path.canonicalize().unwrap_or_else(|_| path.clone());
        let home = canonical(&self.home);
        if home.starts_with(shared) {
            return Some(home);
        }
        let mut private = self.private.iter().map(canonical);
        private.find(|path| path.starts_with(shared) || shared.starts_with(path))
    }
}

/// Repository files that look like cwrap policy. They are never read, because
/// the guest can write to the repository.
const IGNORED_POLICY_FILES: [&str; 3] = ["cwrap.toml", ".cwrap.toml", ".cwrap"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub root: PathBuf,
    pub id: String,
    /// Prefix for the names of this workspace's containers and volumes.
    pub name: String,
    pub guest_cwd: String,
}

impl Workspace {
    /// Uses `explicit` as the workspace root, or the Git root enclosing `cwd`,
    /// or `cwd` itself.
    pub fn resolve(explicit: Option<&Path>, cwd: &Path, protected: &Protected) -> Result<Self> {
        let start = explicit.unwrap_or(cwd);
        let start = start
            .canonicalize()
            .with_context(|| format!("cannot resolve workspace {}", start.display()))?;
        if !start.is_dir() {
            bail!("workspace {} is not a directory", start.display());
        }
        let root = match explicit {
            Some(_) => start.clone(),
            None => git_root(&start).unwrap_or(&start).to_path_buf(),
        };
        if let Some(path) = protected.exposed_by(&root) {
            bail!(
                "refusing to use {} as a workspace: it would expose {} to the guest",
                root.display(),
                path.display()
            );
        }
        let sub = start.strip_prefix(&root).unwrap_or(Path::new(""));
        let mut workspace = Self::from_canonical(root)?;
        if !sub.as_os_str().is_empty() {
            let sub = sub.to_str().context("working directory is not UTF-8")?;
            workspace.guest_cwd = format!("{GUEST_ROOT}/{sub}");
        }
        Ok(workspace)
    }

    pub fn from_canonical(root: PathBuf) -> Result<Self> {
        let text = root
            .to_str()
            .with_context(|| format!("workspace path {} is not UTF-8", root.display()))?;
        check_mount_path(text)?;
        let id = hex_digest(text.as_bytes())[..16].to_string();
        let base = root.file_name().and_then(|n| n.to_str()).unwrap_or("root");
        let name = format!("cwrap-{}-{id}", slug(base));
        Ok(Self {
            root,
            id,
            name,
            guest_cwd: GUEST_ROOT.to_string(),
        })
    }

    pub fn ignored_policy_files(&self) -> Vec<PathBuf> {
        IGNORED_POLICY_FILES
            .iter()
            .map(|name| self.root.join(name))
            .filter(|path| path.symlink_metadata().is_ok())
            .collect()
    }

    /// A linked worktree keeps its Git data outside the mounted directory.
    pub fn is_linked_worktree(&self) -> bool {
        self.root.join(".git").is_file()
    }
}

/// `container --mount` splits on commas and has no escape syntax.
pub fn check_mount_path(path: &str) -> Result<()> {
    if path.contains([',', '=']) || path.chars().any(char::is_control) {
        bail!("path {path:?} contains a character that `container --mount` cannot represent");
    }
    Ok(())
}

pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn git_root(start: &Path) -> Option<&Path> {
    start.ancestors().find(|dir| dir.join(".git").exists())
}

fn slug(name: &str) -> String {
    let mapped: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(20)
        .collect();
    let trimmed = mapped.trim_matches('-');
    if trimmed.is_empty() {
        "workspace"
    } else {
        trimmed
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn aliases_of_one_directory_share_an_id() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("Repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();

        let direct = Workspace::resolve(None, &repo, &Protected::default()).unwrap();
        let linked = Workspace::resolve(Some(&link), dir.path(), &Protected::default()).unwrap();
        let nested = Workspace::resolve(None, &repo.join("src"), &Protected::default()).unwrap();
        let dotted = Workspace::resolve(
            Some(&repo.join("src/..")),
            dir.path(),
            &Protected::default(),
        )
        .unwrap();

        assert_eq!(direct, linked);
        assert_eq!(direct, dotted);
        assert_eq!(direct.id, nested.id);
        assert_eq!(nested.guest_cwd, "/workspace/src");

        // Default APFS volumes are case-insensitive.
        let upper = dir.path().join("REPO");
        if upper.exists() {
            let cased =
                Workspace::resolve(Some(&upper), dir.path(), &Protected::default()).unwrap();
            assert_eq!(direct.id, cased.id);
        }
    }

    #[test]
    fn ids_are_stable_and_distinct() {
        let a = Workspace::from_canonical("/work/app".into()).unwrap();
        let b = Workspace::from_canonical("/other/app".into()).unwrap();
        // Pinned: changing the derivation orphans existing containers.
        assert_eq!(a.id, hex_digest(b"/work/app")[..16]);
        assert_eq!(a.name, format!("cwrap-app-{}", a.id));
        assert_ne!(a.name, b.name);
    }

    #[test]
    fn names_are_valid_container_ids() {
        let ws = Workspace::from_canonical("/w/Ünï Çode__a very long project name".into()).unwrap();
        assert!(ws.name.len() <= 50);
        assert!(
            ws.name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }

    #[test]
    fn refuses_protected_and_unmountable_roots() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = home.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let policy = home.join(".config/cwrap");
        fs::create_dir_all(policy.join("projects")).unwrap();
        let protected = Protected {
            home: home.clone(),
            private: vec![policy.clone()],
        };
        for inside in [&policy, &policy.join("projects"), &home.join(".config")] {
            assert!(Workspace::resolve(Some(inside), &home, &protected).is_err());
        }
        assert!(Workspace::resolve(Some(&home), &home, &protected).is_err());
        assert!(Workspace::resolve(Some(dir.path()), &home, &protected).is_err());
        assert!(Workspace::resolve(Some(&repo), &home, &protected).is_ok());
        assert!(Workspace::from_canonical("/w/a,readonly".into()).is_err());
    }
}
