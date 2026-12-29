//! Trusted host policy under `~/.config/cwrap`.
//!
//! Nothing here is ever read from the workspace: the guest can write to it.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::workspace::{GUEST_ROOT, Workspace, check_mount_path};

pub const GUEST_HOME: &str = "/home/agent";
pub const OFFLINE: &str = "offline";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Network {
    /// No network interface
    None,
    /// Apple's NAT network: internet, LAN and host
    Default,
    /// A host-only network without external access
    HostOnly,
}

impl Network {
    pub fn as_str(self) -> &'static str {
        match self {
            Network::None => "none",
            Network::Default => "default",
            Network::HostOnly => "host-only",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capabilities {
    /// Drop every Linux capability.
    #[default]
    None,
    /// Keep Apple's regular-container capability set.
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub source: PathBuf,
    pub target: String,
}

/// `network` has no default, so redefining a built-in profile cannot change
/// its exposure by omission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub network: Network,
    #[serde(default)]
    pub ssh: bool,
    /// Names of host variables to forward. Values are never stored.
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub masked_paths: Vec<String>,
    #[serde(default)]
    pub read_only_paths: Vec<String>,
    /// Always mounted read-only.
    #[serde(default)]
    pub mounts: Vec<Mount>,
}

impl Profile {
    fn builtin(network: Network) -> Self {
        Self {
            network,
            ssh: false,
            env: vec![],
            capabilities: Capabilities::None,
            masked_paths: vec![],
            read_only_paths: vec![],
            mounts: vec![],
        }
    }

    fn validate(&self, name: &str, protected: &[PathBuf]) -> Result<()> {
        if name == OFFLINE && (self.network != Network::None || self.ssh || !self.env.is_empty()) {
            bail!("profile `offline` cannot enable network, ssh or env; define another profile");
        }
        self.env.iter().try_for_each(|name| check_env_name(name))?;
        for path in self.masked_paths.iter().chain(&self.read_only_paths) {
            if !path.starts_with('/') {
                bail!("masked and read-only path {path:?} must be absolute");
            }
        }
        for mount in &self.mounts {
            check_mount(mount, protected)?;
        }
        Ok(())
    }
}

pub fn check_env_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let head = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !head || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        // Do not echo the input: a common mistake is NAME=secret.
        bail!("environment entries must be variable names without values");
    }
    Ok(())
}

fn check_mount(mount: &Mount, protected: &[PathBuf]) -> Result<()> {
    let source = mount
        .source
        .canonicalize()
        .with_context(|| format!("mount source {}", mount.source.display()))?;
    if !mount.source.is_absolute() {
        bail!("mount source {} must be absolute", mount.source.display());
    }
    for path in protected {
        let path = path.canonicalize().unwrap_or_else(|_| path.clone());
        if path.starts_with(&source) {
            bail!(
                "mount source {} would expose {}",
                source.display(),
                path.display()
            );
        }
    }
    check_mount_path(source.to_str().context("mount source is not UTF-8")?)?;
    check_mount_path(&mount.target)?;
    let target = Path::new(&mount.target);
    if !target.is_absolute()
        || target.components().any(|c| c.as_os_str() == "..")
        || [Path::new("/"), Path::new(GUEST_HOME)].contains(&target)
        || target.starts_with(GUEST_ROOT)
    {
        bail!("mount target {:?} is not allowed", mount.target);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ImageSource {
    Reference {
        reference: String,
    },
    /// `sha256` pins the reviewed content, since the guest may be able to
    /// edit a Containerfile that lives in the workspace.
    Containerfile {
        path: PathBuf,
        sha256: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Global {
    pub default_profile: String,
    pub cpus: u32,
    pub memory: String,
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Global {
    fn default() -> Self {
        Self {
            default_profile: OFFLINE.to_string(),
            cpus: 4,
            memory: "4G".to_string(),
            profiles: BTreeMap::new(),
        }
    }
}

impl Global {
    pub fn profile(&self, name: &str) -> Result<Profile> {
        if let Some(profile) = self.profiles.get(name) {
            return Ok(profile.clone());
        }
        Ok(Profile::builtin(match name {
            OFFLINE => Network::None,
            "agent" => Network::Default,
            "host-only" => Network::HostOnly,
            _ => bail!("unknown profile `{name}`"),
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageSource>,
}

pub fn check_memory(value: &str) -> Result<()> {
    let digits = value.trim_end_matches(|c: char| "KMGTPkmgtp".contains(c));
    if digits.is_empty()
        || value.len() - digits.len() > 1
        || !digits.chars().all(|c| c.is_ascii_digit())
    {
        bail!("invalid memory size {value:?}; use a value such as 8G");
    }
    Ok(())
}

/// Image reference -> digest accepted for it.
type ImageRecords = BTreeMap<String, String>;

pub struct Store {
    dir: PathBuf,
    /// Paths that no workspace or mount may expose.
    protected: Vec<PathBuf>,
}

impl Store {
    pub fn new(dir: PathBuf, protected: Vec<PathBuf>) -> Self {
        Self { dir, protected }
    }

    pub fn global(&self) -> Result<Global> {
        let path = self.dir.join("config.toml");
        let global: Global = self.read(&path)?.unwrap_or_default();
        check_memory(&global.memory)?;
        for (name, profile) in &global.profiles {
            profile
                .validate(name, &self.protected)
                .with_context(|| format!("profile `{name}` in {}", path.display()))?;
        }
        global.profile(&global.default_profile)?;
        Ok(global)
    }

    pub fn project(&self, workspace: &Workspace) -> Result<Option<Project>> {
        let path = self.project_path(workspace);
        let project: Option<Project> = self.read(&path)?;
        if let Some(project) = &project {
            if project.path != workspace.root {
                bail!(
                    "{} is registered for {}",
                    path.display(),
                    project.path.display()
                );
            }
            project.memory.as_deref().map(check_memory).transpose()?;
        }
        Ok(project)
    }

    pub fn save_project(&self, workspace: &Workspace, project: &Project) -> Result<PathBuf> {
        let path = self.project_path(workspace);
        write_private(&path, toml::to_string_pretty(project)?.as_bytes())?;
        Ok(path)
    }

    pub fn image_digest(&self, reference: &str) -> Result<Option<String>> {
        Ok(self.images()?.remove(reference))
    }

    /// Records the accepted digest, or forgets it when `digest` is `None`.
    pub fn record_image(&self, reference: &str, digest: Option<&str>) -> Result<()> {
        create_private_dir(&self.dir)?;
        // Workspaces share this file, so their own locks do not cover it.
        let lock = File::create(self.dir.join("images.lock"))?;
        lock.lock()?;
        let mut images = self.images()?;
        match digest {
            Some(digest) => images.insert(reference.to_string(), digest.to_string()),
            None => images.remove(reference),
        };
        write_private(
            &self.images_path(),
            toml::to_string_pretty(&images)?.as_bytes(),
        )
    }

    fn images(&self) -> Result<ImageRecords> {
        Ok(self.read(&self.images_path())?.unwrap_or_default())
    }

    fn images_path(&self) -> PathBuf {
        self.dir.join("images.toml")
    }

    fn project_path(&self, workspace: &Workspace) -> PathBuf {
        self.dir
            .join("projects")
            .join(format!("{}.toml", workspace.id))
    }

    fn read<T: DeserializeOwned>(&self, path: &Path) -> Result<Option<T>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        check_trusted(&self.dir)?;
        check_trusted(path)?;
        toml::from_str(&text)
            .map(Some)
            .with_context(|| format!("invalid policy file {}", path.display()))
    }
}

fn check_trusted(path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        bail!(
            "{} must be owned by you and not writable by others (chmod go-w)",
            path.display()
        );
    }
    Ok(())
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))
}

/// Atomically replaces `path` with a 0600 file.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    create_private_dir(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("cfg");
        create_private_dir(&config).unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join("tools")).unwrap();
        (dir, Store::new(config, vec![home]))
    }

    fn write_global(store: &Store, text: &str) {
        write_private(&store.dir.join("config.toml"), text.as_bytes()).unwrap();
    }

    #[test]
    fn defaults_are_offline() {
        let (_dir, store) = store();
        let global = store.global().unwrap();
        let profile = global.profile(&global.default_profile).unwrap();
        assert_eq!(profile, Profile::builtin(Network::None));
    }

    #[test]
    fn project_round_trips_privately() {
        let (_dir, store) = store();
        let ws = Workspace::from_canonical("/work/app".into()).unwrap();
        assert_eq!(store.project(&ws).unwrap(), None);
        let project = Project {
            path: ws.root.clone(),
            profile: Some("agent".into()),
            cpus: Some(2),
            memory: Some("8G".into()),
            image: Some(ImageSource::Containerfile {
                path: "/work/app/Containerfile".into(),
                sha256: "ab".into(),
            }),
        };
        let path = store.save_project(&ws, &project).unwrap();
        assert_eq!(store.project(&ws).unwrap(), Some(project));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        let other = Workspace::from_canonical("/work/other".into()).unwrap();
        assert_eq!(store.project(&other).unwrap(), None);
    }

    #[test]
    fn image_records_can_be_replaced_and_forgotten() {
        let (_dir, store) = store();
        store.record_image("a:1", Some("sha256:1")).unwrap();
        store.record_image("a:1", Some("sha256:2")).unwrap();
        assert_eq!(
            store.image_digest("a:1").unwrap().as_deref(),
            Some("sha256:2")
        );
        store.record_image("a:1", None).unwrap();
        assert_eq!(store.image_digest("a:1").unwrap(), None);
    }

    #[test]
    fn malformed_or_unsafe_policy_is_rejected() {
        for text in [
            "default_profile = ",
            "unknown_key = 1",
            "default_profile = 'missing'",
            "memory = '--rm'",
            "[profiles.x]\nssh = true",
            "[profiles.offline]\nnetwork = 'default'",
            "[profiles.x]\nnetwork = 'none'\nenv = ['TOKEN=hunter2']",
            "[profiles.x]\nnetwork = 'none'\nmasked_paths = ['etc']",
        ] {
            let (_dir, store) = store();
            write_global(&store, text);
            let error = format!("{:#}", store.global().expect_err(text));
            assert!(!error.contains("hunter2") || text.contains("TOKEN"));
        }
    }

    #[test]
    fn group_writable_policy_is_rejected() {
        let (_dir, store) = store();
        write_global(&store, "cpus = 2");
        let path = store.dir.join("config.toml");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(store.global().is_err());
    }

    #[test]
    fn mounts_cannot_expose_home_or_shadow_the_workspace() {
        let (dir, store) = store();
        let home = dir.path().join("home");
        for (source, target, ok) in [
            (home.join("tools"), "/opt/tools", true),
            (home.clone(), "/opt/home", false),
            (dir.path().to_path_buf(), "/opt/all", false),
            (home.join("tools"), "/workspace/x", false),
            (home.join("tools"), "/opt/../workspace", false),
            (home.join("missing"), "/opt/tools", false),
        ] {
            let mount = Mount {
                source,
                target: target.into(),
            };
            assert_eq!(
                check_mount(&mount, &store.protected).is_ok(),
                ok,
                "{mount:?}"
            );
        }
    }
}
