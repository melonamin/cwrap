//! Typed adapter around Apple's `container` CLI. All calls use argument
//! arrays; nothing here deletes state on its own.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// First release with `container list --label`.
pub const MIN_VERSION: (u32, u32, u32) = (1, 8, 0);

const QUERY: Duration = Duration::from_secs(30);
const CHANGE: Duration = Duration::from_secs(180);

#[derive(Debug, Error)]
pub enum Error {
    #[error(
        "cannot run `{bin}`: {source}\ninstall Apple container 1.8.0 or newer: https://github.com/apple/container/releases"
    )]
    Spawn { bin: String, source: std::io::Error },
    #[error("`container {command}` failed ({status}): {stderr}")]
    Failed {
        command: String,
        status: ExitStatus,
        stderr: String,
    },
    #[error("`container {command}` did not finish within {seconds}s")]
    Timeout { command: String, seconds: u64 },
    #[error("`container {command}` returned unexpected output: {source}")]
    Malformed {
        command: String,
        source: serde_json::Error,
    },
    #[error(
        "Apple container {found} is too old; cwrap needs 1.8.0 or newer. After upgrading, run `container system stop` so the new service starts"
    )]
    TooOld { found: String },
    #[error(
        "the Apple container service did not start: {0}\nrun `container system start` to repair it, then `cwrap doctor`"
    )]
    Service(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatus {
    pub status: String,
    pub server: Option<Component>,
    pub paths: Option<SystemPaths>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Component {
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemPaths {
    pub app_root: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Descriptor {
    pub digest: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Image {
    configuration: ImageConfiguration,
}

#[derive(Debug, Clone, Deserialize)]
struct ImageConfiguration {
    descriptor: Descriptor,
}

impl Image {
    pub fn digest(&self) -> &str {
        &self.configuration.descriptor.digest
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Container {
    pub id: String,
    pub configuration: ContainerConfiguration,
    pub status: ContainerStatus,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContainerConfiguration {
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    pub image: ContainerImage,
    #[serde(default)]
    pub ssh: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContainerImage {
    pub reference: String,
    pub descriptor: Descriptor,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContainerStatus {
    pub state: String,
}

impl Container {
    pub fn label(&self, name: &str) -> Option<&str> {
        self.configuration.labels.get(name).map(String::as_str)
    }

    pub fn is_running(&self) -> bool {
        self.status.state == "running"
    }
}

/// The common shape of `volume list` and `network list` items.
#[derive(Debug, Clone, Deserialize)]
pub struct Resource {
    pub id: String,
    pub configuration: ResourceConfiguration,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResourceConfiguration {
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub mode: Option<String>,
}

pub struct Runtime {
    bin: PathBuf,
    verbose: bool,
}

impl Runtime {
    pub fn new(bin: PathBuf, verbose: bool) -> Self {
        Self { bin, verbose }
    }

    fn command(&self, args: &[String]) -> Command {
        if self.verbose {
            eprintln!("cwrap: + {} {}", self.bin.display(), args.join(" "));
        }
        let mut command = Command::new(&self.bin);
        command.args(args);
        command
    }

    fn spawn_error(&self, source: std::io::Error) -> Error {
        Error::Spawn {
            bin: self.bin.display().to_string(),
            source,
        }
    }

    /// Runs without stdin and captures output, whatever the exit status.
    pub fn capture(&self, args: &[String], timeout: Duration) -> Result<Captured> {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait().map_err(|e| self.spawn_error(e))? {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    // The readers are left behind: a grandchild may still
                    // hold the pipes open.
                    return Err(Error::Timeout {
                        command: describe(args),
                        seconds: timeout.as_secs(),
                    });
                }
                None => thread::sleep(Duration::from_millis(5)),
            }
        };
        Ok(Captured {
            status,
            stdout: stdout.join().unwrap_or_default(),
            stderr: String::from_utf8_lossy(&stderr.join().unwrap_or_default())
                .trim()
                .to_string(),
        })
    }

    fn checked(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>> {
        let out = self.capture(args, timeout)?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        Err(failed(args, out))
    }

    fn json<T: DeserializeOwned>(&self, args: &[String]) -> Result<T> {
        let bytes = self.checked(args, QUERY)?;
        parse(args, &bytes)
    }

    /// Runs a long, user-visible command with inherited streams.
    pub fn inherit(&self, args: &[String]) -> Result<()> {
        let status = self
            .command(args)
            .status()
            .map_err(|e| self.spawn_error(e))?;
        if status.success() {
            return Ok(());
        }
        Err(Error::Failed {
            command: describe(args),
            status,
            stderr: "see the output above".into(),
        })
    }

    /// Replaces this process, so the terminal, signals and exit status belong
    /// to `container` directly. Returns only on failure.
    pub fn replace(&self, args: &[String]) -> Error {
        let source = self.command(args).exec();
        self.spawn_error(source)
    }

    pub fn client_version(&self) -> Result<String> {
        let out = self.checked(&strings(&["--version"]), QUERY)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// `None` when the service is not running.
    pub fn system_status(&self) -> Result<Option<SystemStatus>> {
        let args = strings(&["system", "status", "--format", "json"]);
        let out = self.capture(&args, QUERY)?;
        match parse::<SystemStatus>(&args, &out.stdout) {
            Ok(status) if status.status == "running" => Ok(Some(status)),
            Ok(_) => Ok(None),
            Err(_) if !out.status.success() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Checks versions and starts the service when it is stopped.
    pub fn ensure_service(&self) -> Result<()> {
        if let Some(status) = self.system_status()? {
            // Releases before 1.8.0 do not report the server version.
            return match status.server {
                Some(server) => check_version(&server.version),
                None => check_version(&self.client_version()?),
            };
        }
        check_version(&self.client_version()?)?;
        eprintln!("cwrap: starting the Apple container service");
        // A missing kernel is a ~680 MB download, so it is never implicit.
        let args = strings(&["system", "start", "--disable-kernel-install"]);
        self.checked(&args, CHANGE)
            .map_err(|e| Error::Service(e.to_string()))?;
        match self.system_status()? {
            Some(_) => Ok(()),
            None => Err(Error::Service("it is still not running".into())),
        }
    }

    pub fn image(&self, reference: &str) -> Result<Option<Image>> {
        let args = strings(&["image", "inspect", reference]);
        let out = self.capture(&args, QUERY)?;
        if out.status.success() {
            return Ok(parse::<Vec<Image>>(&args, &out.stdout)?.into_iter().next());
        }
        if out.stderr.contains("not found") {
            return Ok(None);
        }
        Err(failed(&args, out))
    }

    pub fn containers(&self, label: &str) -> Result<Vec<Container>> {
        self.json(&strings(&[
            "list", "--all", "--format", "json", "--label", label,
        ]))
    }

    pub fn volumes(&self) -> Result<Vec<Resource>> {
        self.json(&strings(&["volume", "list", "--format", "json"]))
    }

    pub fn networks(&self) -> Result<Vec<Resource>> {
        self.json(&strings(&["network", "list", "--format", "json"]))
    }

    /// Runs a state-changing command and discards its output.
    pub fn change(&self, args: &[&str]) -> Result<()> {
        self.change_owned(&strings(args))
    }

    pub fn change_owned(&self, args: &[String]) -> Result<()> {
        self.checked(args, CHANGE).map(drop)
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

fn parse<T: DeserializeOwned>(args: &[String], bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|source| Error::Malformed {
        command: describe(args),
        source,
    })
}

fn failed(args: &[String], out: Captured) -> Error {
    let mut stderr = out.stderr;
    if let Some(signal) = out.status.signal() {
        stderr = format!("killed by signal {signal}. {stderr}");
    }
    if stderr.to_lowercase().contains("kernel") {
        stderr.push_str(
            "\nif no kernel is installed, run `container system kernel set --recommended`",
        );
    }
    Error::Failed {
        command: describe(args),
        status: out.status,
        stderr,
    }
}

/// Only the subcommand: the rest can hold user arguments.
fn describe(args: &[String]) -> String {
    let words = match args.first().map(String::as_str) {
        Some("image" | "volume" | "network" | "system") => 2,
        _ => 1,
    };
    args[..words.min(args.len())].join(" ")
}

pub fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}

/// Finds the first `x.y.z` in `text`.
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    text.split_whitespace().find_map(|word| {
        let mut parts = word
            .split(['.', '-', '+'])
            .map(|part| part.parse::<u32>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    })
}

fn check_version(text: &str) -> Result<()> {
    match parse_version(text) {
        Some(version) if version >= MIN_VERSION => Ok(()),
        _ => Err(Error::TooOld { found: text.into() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(script: &str) -> (tempfile::TempDir, Runtime) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("container");
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, Runtime::new(bin, false))
    }

    #[test]
    fn failures_keep_status_and_stderr_but_not_arguments() {
        let (_dir, rt) = fake("echo broken >&2; exit 7");
        let error = rt.change(&["create", "--env", "secret"]).unwrap_err();
        let Error::Failed { status, stderr, .. } = &error else {
            panic!("{error}");
        };
        assert_eq!(status.code(), Some(7));
        assert_eq!(stderr, "broken");
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn malformed_json_is_reported() {
        let (_dir, rt) = fake("echo '{oops'");
        assert!(matches!(rt.containers("a=b"), Err(Error::Malformed { .. })));
    }

    #[test]
    fn slow_commands_time_out() {
        let (_dir, rt) = fake("sleep 20");
        let started = Instant::now();
        let result = rt.capture(&strings(&["list"]), Duration::from_millis(200));
        assert!(matches!(result, Err(Error::Timeout { .. })));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn missing_executable_explains_installation() {
        let rt = Runtime::new("/nonexistent/container".into(), false);
        let error = rt.client_version().unwrap_err().to_string();
        assert!(error.contains("install Apple container"));
    }

    #[test]
    fn image_lookup_separates_absent_from_broken() {
        let (_dir, rt) = fake("echo 'Error: image not found: x' >&2; exit 1");
        assert!(rt.image("x").unwrap().is_none());
        let (_dir, rt) = fake("echo 'Error: XPC connection error' >&2; exit 1");
        assert!(rt.image("x").is_err());
    }

    #[test]
    fn old_service_is_rejected_and_never_started() {
        let (dir, rt) = fake(
            r#"case "$1" in
              --version) echo "container CLI version 1.0.0 (build: release)";;
              *) echo "$@" >> "$(dirname "$0")/log"; echo "apiserver is not running"; exit 1;;
            esac"#,
        );
        assert!(matches!(rt.ensure_service(), Err(Error::TooOld { .. })));
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(!log.contains("system start"));
    }

    #[test]
    fn service_start_failure_has_a_repair_instruction() {
        let (_dir, rt) = fake(
            r#"case "$1 $2" in
              "--version "*) echo "container CLI version 1.8.0";;
              *) echo "launchd said no" >&2; exit 1;;
            esac"#,
        );
        let error = rt.ensure_service().unwrap_err().to_string();
        assert!(error.contains("launchd said no") && error.contains("container system start"));
    }

    #[test]
    fn versions_parse() {
        let text = "container CLI version 1.8.0 (build: release, commit: 762220b)";
        assert_eq!(parse_version(text), Some((1, 8, 0)));
        assert_eq!(parse_version("1.10.2-beta"), Some((1, 10, 2)));
        assert_eq!(parse_version("unknown"), None);
    }

    /// Trimmed from `container list --all --format json` 1.8.0.
    #[test]
    fn container_json_parses() {
        let text = r#"[{"configuration":{"capDrop":["ALL"],"id":"p1","image":{"descriptor":
          {"digest":"sha256:49","mediaType":"x","size":9218},"reference":"docker.io/library/alpine:3.22"},
          "labels":{"cwrap.workspace":"x"},"networks":[]},"id":"p1",
          "status":{"networks":[],"startedDate":"2026-12-29T15:36:44Z","state":"running"}}]"#;
        let list: Vec<Container> = serde_json::from_str(text).unwrap();
        assert!(list[0].is_running());
        assert_eq!(list[0].label("cwrap.workspace"), Some("x"));
        assert_eq!(list[0].configuration.image.descriptor.digest, "sha256:49");
    }

    /// Trimmed from `container image inspect` 1.8.0.
    #[test]
    fn image_json_parses() {
        let text = r#"[{"configuration":{"creationDate":"2026-11-05T17:59:40Z","descriptor":
          {"digest":"sha256:49","mediaType":"x","size":9218},"name":"docker.io/library/alpine:3.22"},
          "id":"49","variants":[]}]"#;
        let list: Vec<Image> = serde_json::from_str(text).unwrap();
        assert_eq!(list[0].digest(), "sha256:49");
    }
}
