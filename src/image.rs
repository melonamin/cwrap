//! Agent image selection, building and identity.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{ImageSource, Project, Store, check_memory};
use crate::runtime::{Runtime, strings};
use crate::workspace::{Workspace, hex_digest};

/// The `localhost/` registry keeps a missing image from resolving to a
/// stranger's repository on Docker Hub.
pub const DEFAULT_REFERENCE: &str = concat!("localhost/cwrap-agents:", env!("CARGO_PKG_VERSION"));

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
        Some(ImageSource::Reference { reference }) => reference.clone(),
        Some(ImageSource::Containerfile { .. }) => {
            format!("localhost/cwrap-project-{}:latest", workspace.id)
        }
    }
}

/// Finds the image locally, pulling registered references, and holds it to
/// the digest recorded when it was first accepted.
pub fn resolve(
    rt: &Runtime,
    store: &Store,
    project: Option<&Project>,
    workspace: &Workspace,
) -> Result<Resolved> {
    let reference = reference(project, workspace);
    let mut image = rt.image(&reference)?;
    if image.is_none() {
        if !matches!(source(project), Some(ImageSource::Reference { .. })) {
            bail!("image {reference} has not been built; run `cwrap image build`");
        }
        // Without a platform, every architecture is unpacked.
        rt.inherit(&strings(&[
            "image",
            "pull",
            "--platform",
            PLATFORM,
            &reference,
        ]))?;
        image = rt.image(&reference)?;
    }
    let digest = image
        .with_context(|| format!("image {reference} is missing after the pull"))?
        .digest()
        .to_string();
    match store.image_digest(&reference)? {
        Some(recorded) if recorded != digest => bail!(
            "image {reference} is now {digest}, but {recorded} was accepted\n\
             run `cwrap image build` for a built image, or `cwrap project register --image {reference}` to accept the change"
        ),
        Some(_) => {}
        None => store.record_image(&reference, Some(&digest))?,
    }
    Ok(Resolved { reference, digest })
}

pub fn build(
    rt: &Runtime,
    store: &Store,
    project: Option<&Project>,
    workspace: &Workspace,
    options: &BuildOptions,
) -> Result<Resolved> {
    let staging = tempfile::tempdir()?;
    let containerfile = staging.path().join("Containerfile");
    let context: PathBuf = match source(project) {
        Some(ImageSource::Reference { reference }) => {
            bail!("this project uses the registered image {reference}, which cwrap does not build")
        }
        Some(ImageSource::Containerfile { path, sha256 }) => {
            let bytes =
                fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
            if hex_digest(&bytes) != *sha256 {
                bail!(
                    "{} changed since it was registered; review it, then run `cwrap project register --containerfile {}`",
                    path.display(),
                    path.display()
                );
            }
            // Build the verified bytes, not whatever the path holds later.
            fs::write(&containerfile, bytes)?;
            path.parent().context("Containerfile has no parent")?.into()
        }
        None => {
            for (name, text) in DEFAULT_CONTEXT {
                fs::write(staging.path().join(name), text)?;
            }
            staging.path().into()
        }
    };

    let reference = reference(project, workspace);
    let mut args = strings(&["build", "--platform", PLATFORM, "--tag", &reference]);
    args.extend(["--file".into(), utf8(&containerfile)?]);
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
    args.push(utf8(&context)?);
    rt.inherit(&args)?;

    let digest = rt
        .image(&reference)?
        .with_context(|| format!("the build finished without producing {reference}"))?
        .digest()
        .to_string();
    store.record_image(&reference, Some(&digest))?;
    Ok(Resolved { reference, digest })
}

/// Pins the current content of a Containerfile.
pub fn containerfile_source(path: &Path) -> Result<ImageSource> {
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    let bytes = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(ImageSource::Containerfile {
        sha256: hex_digest(&bytes),
        path,
    })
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
