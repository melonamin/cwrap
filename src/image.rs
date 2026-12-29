//! Agent image selection, building and identity.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::{ImageSource, Project, Store, check_memory};
use crate::runtime::{Runtime, strings};
use crate::workspace::{Workspace, hex_digest};

/// The `localhost/` registry keeps a missing image from resolving to a
/// stranger's repository on Docker Hub.
pub const DEFAULT_REFERENCE: &str = concat!("localhost/cwrap-agents:", env!("CARGO_PKG_VERSION"));

/// Contexts are read into the hash, so they are meant to be small.
const MAX_CONTEXT: u64 = 64 << 20;

const PLATFORM: &str = "linux/arm64";

const DEFAULT_CONTEXT: [(&str, &str); 3] = [
    ("Containerfile", include_str!("../image/Containerfile")),
    ("package.json", include_str!("../image/package.json")),
    (
        "package-lock.json",
        include_str!("../image/package-lock.json"),
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub reference: String,
    pub digest: String,
}

#[derive(Debug, Default)]
pub struct BuildOptions {
    pub cpus: Option<u32>,
    pub memory: Option<String>,
    pub no_cache: bool,
}

fn source(project: Option<&Project>) -> Option<&ImageSource> {
    project.and_then(|p| p.image.as_ref())
}

pub fn reference(project: Option<&Project>, workspace: &Workspace) -> String {
    match source(project) {
        None => DEFAULT_REFERENCE.to_string(),
        Some(ImageSource::Reference { reference, .. }) => reference.clone(),
        Some(ImageSource::Containerfile { .. }) => {
            format!("localhost/cwrap-project-{}:latest", workspace.id)
        }
    }
}

/// The digest the host accepted: at registration, or at the last build.
pub fn accepted_digest(
    store: &Store,
    project: Option<&Project>,
    workspace: &Workspace,
) -> Result<Option<String>> {
    match source(project) {
        Some(ImageSource::Reference { digest, .. }) => Ok(Some(digest.clone())),
        _ => store.image_digest(&reference(project, workspace)),
    }
}

/// Finds the image, pulling registered references, and refuses any digest
/// other than the accepted one.
pub fn resolve(
    rt: &Runtime,
    store: &Store,
    project: Option<&Project>,
    workspace: &Workspace,
) -> Result<Resolved> {
    let reference = reference(project, workspace);
    let registered = matches!(source(project), Some(ImageSource::Reference { .. }));
    let Some(accepted) = accepted_digest(store, project, workspace)? else {
        bail!("image {reference} has not been built; run `cwrap image build`");
    };
    let digest = if registered {
        local_or_pulled(rt, &reference)?
    } else {
        rt.image(&reference)?
            .with_context(|| format!("image {reference} is missing; run `cwrap image build`"))?
            .digest()
            .to_string()
    };
    if digest != accepted {
        let fix = if registered {
            format!("cwrap project register --image {reference}")
        } else {
            "cwrap image build".to_string()
        };
        bail!(
            "image {reference} is now {digest}, but {accepted} was accepted\nrun `{fix}` to accept a new image"
        );
    }
    Ok(Resolved { reference, digest })
}

fn local_or_pulled(rt: &Runtime, reference: &str) -> Result<String> {
    let mut image = rt.image(reference)?;
    if image.is_none() {
        // Without a platform, every architecture is unpacked.
        let pull = ["image", "pull", "--platform", PLATFORM, reference];
        rt.inherit(&strings(&pull))?;
        image = rt.image(reference)?;
    }
    Ok(image
        .with_context(|| format!("image {reference} is missing after the pull"))?
        .digest()
        .to_string())
}

/// Accepts the digest that `reference` has now.
pub fn reference_source(rt: &Runtime, reference: String) -> Result<ImageSource> {
    check_reference(&reference)?;
    let digest = local_or_pulled(rt, &reference)?;
    Ok(ImageSource::Reference { reference, digest })
}

pub fn build(
    rt: &Runtime,
    store: &Store,
    project: Option<&Project>,
    workspace: &Workspace,
    options: &BuildOptions,
) -> Result<Resolved> {
    let staging = tempfile::tempdir()?;
    // Only staged copies are built, so nothing can change after the check.
    let context = staging.path();
    let file_name = match source(project) {
        Some(ImageSource::Reference { reference, .. }) => {
            bail!("this project uses the registered image {reference}, which cwrap does not build")
        }
        Some(ImageSource::Containerfile { path, sha256 }) => {
            let (dir, name) = split(path)?;
            if stage(dir, context)? != *sha256 {
                bail!(
                    "{} or a file beside it changed since it was registered; review it, then run `cwrap project register --containerfile {}`",
                    path.display(),
                    path.display()
                );
            }
            name
        }
        None => {
            for (name, text) in DEFAULT_CONTEXT {
                fs::write(context.join(name), text)?;
            }
            Path::new("Containerfile")
        }
    };

    let reference = reference(project, workspace);
    let mut args = strings(&["build", "--platform", PLATFORM, "--tag", &reference]);
    args.extend(["--file".into(), utf8(&context.join(file_name))?]);
    if let Some(cpus) = options.cpus {
        args.extend(["--cpus".into(), cpus.to_string()]);
    }
    if let Some(memory) = &options.memory {
        check_memory(memory)?;
        args.extend(["--memory".into(), memory.clone()]);
    }
    if options.no_cache {
        args.push("--no-cache".into());
    }
    args.push(utf8(context)?);
    rt.inherit(&args)?;

    let digest = rt
        .image(&reference)?
        .with_context(|| format!("the build finished without producing {reference}"))?
        .digest()
        .to_string();
    store.record_image(&reference, &digest)?;
    Ok(Resolved { reference, digest })
}

/// Pins the current content of a Containerfile and its directory.
pub fn containerfile_source(path: &Path) -> Result<ImageSource> {
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    let (dir, _) = split(&path)?;
    let sha256 = stage(dir, tempfile::tempdir()?.path())?;
    Ok(ImageSource::Containerfile { path, sha256 })
}

fn split(path: &Path) -> Result<(&Path, &Path)> {
    let dir = path.parent().context("Containerfile has no parent")?;
    let name = path.file_name().context("Containerfile has no name")?;
    Ok((dir, Path::new(name)))
}

/// Copies a build context and returns a hash of what was copied: relative
/// paths, executable bits and contents.
fn stage(from: &Path, to: &Path) -> Result<String> {
    let mut manifest = String::new();
    let mut budget = MAX_CONTEXT;
    stage_dir(from, to, Path::new(""), &mut manifest, &mut budget)?;
    Ok(hex_digest(manifest.as_bytes()))
}

/// Opens a file that a running guest may be replacing. No component of `path`
/// may be a symlink, so a swap cannot redirect the read to another host file.
fn open_regular(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        // Non-blocking, because opening a FIFO would otherwise wait forever.
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {} without symlinks", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(file)
}

fn stage_dir(
    from: &Path,
    to: &Path,
    below: &Path,
    manifest: &mut String,
    budget: &mut u64,
) -> Result<()> {
    let mut entries = fs::read_dir(from.join(below))?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let relative = below.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(to.join(&relative))?;
            *manifest += &format!("dir {relative:?}\n");
            stage_dir(from, to, &relative, manifest, budget)?;
        } else if kind.is_file() {
            let mut bytes = Vec::new();
            let file = open_regular(&entry.path())?;
            let mode = file.metadata()?.permissions().mode() & 0o111;
            file.take(*budget + 1).read_to_end(&mut bytes)?;
            *budget = budget.checked_sub(bytes.len() as u64).with_context(|| {
                format!(
                    "build context {} is larger than {} MiB; move the Containerfile to its own directory",
                    from.display(),
                    MAX_CONTEXT >> 20
                )
            })?;
            let target = to.join(&relative);
            fs::write(&target, &bytes)?;
            let executable = mode != 0;
            let staged = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&target, fs::Permissions::from_mode(staged))?;
            *manifest += &format!("file {relative:?} {executable} {}\n", hex_digest(&bytes));
        } else {
            bail!(
                "build context contains {}, which is not a regular file or directory",
                entry.path().display()
            );
        }
    }
    Ok(())
}

pub fn check_reference(reference: &str) -> Result<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-/:@".contains(c);
    if !reference.starts_with(|c: char| c.is_ascii_alphanumeric()) || !reference.chars().all(valid)
    {
        bail!("invalid image reference {reference:?}");
    }
    Ok(())
}

fn utf8(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_cannot_be_options() {
        assert!(check_reference("docker.io/library/node:24@sha256:ab").is_ok());
        for bad in ["", "--ssh", "a b", "a;b"] {
            assert!(check_reference(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn context_hash_covers_every_file_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let hash = || stage(&root, tempfile::tempdir().unwrap().path());
        fs::create_dir(dir.path().join("sub")).unwrap();
        let script = dir.path().join("sub/setup.sh");
        fs::write(&script, "echo ok").unwrap();
        let first = hash().unwrap();
        assert_eq!(hash().unwrap(), first);

        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let executable = hash().unwrap();
        assert_ne!(executable, first);
        fs::write(&script, "echo evil").unwrap();
        assert_ne!(hash().unwrap(), executable);
        std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
        assert!(hash().is_err());
    }

    /// The states a guest can swap in between listing and opening an entry.
    #[test]
    fn swapped_entries_are_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("secret")).unwrap();
        fs::write(root.join("secret/key"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("secret/key"), root.join("file")).unwrap();
        std::os::unix::fs::symlink(root.join("secret"), root.join("dir")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(root.join("fifo"))
            .status();
        assert!(fifo.unwrap().success());

        assert!(open_regular(&root.join("secret/key")).is_ok());
        for swapped in ["file", "dir/key", "fifo", "secret"] {
            assert!(open_regular(&root.join(swapped)).is_err(), "{swapped}");
        }
    }

    #[test]
    fn agent_versions_are_exact() {
        let package: serde_json::Value = serde_json::from_str(DEFAULT_CONTEXT[1].1).unwrap();
        for (name, version) in package["dependencies"].as_object().unwrap() {
            let version = version.as_str().unwrap();
            assert!(
                version.starts_with(|c: char| c.is_ascii_digit()),
                "{name} {version}"
            );
        }
        assert!(DEFAULT_CONTEXT[0].1.contains("@sha256:"));
    }
}
