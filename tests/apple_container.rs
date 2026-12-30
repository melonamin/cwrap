//! End-to-end checks against the real Apple container runtime.
//!
//! Run with `CWRAP_E2E=1 cargo test --test apple_container -- --nocapture`.
//! Every test owns its workspace, containers and volumes, and purges them.
//! `CWRAP_CONTAINER_BIN` selects a runtime that is not on `PATH`.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

/// Shared policy with the default image built once.
fn config() -> &'static Path {
    static CONFIG: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &CONFIG
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let policy = dir.path().join("policy");
            fs::create_dir(&policy).unwrap();
            let shared = dir.path().join("shared");
            fs::create_dir(&shared).unwrap();
            fs::write(shared.join("note"), "read me\n").unwrap();
            fs::write(
                policy.join("config.toml"),
                format!(
                    "cpus = 2\nmemory = '1G'\n\
                     [profiles.extra]\nnetwork = 'none'\nenv = ['CWRAP_POLICY_VAR']\n\
                     capabilities = 'default'\nmasked_paths = ['/etc/hostname']\n\
                     [[profiles.extra.mounts]]\nsource = '{}'\ntarget = '/opt/shared'\n",
                    shared.display()
                ),
            )
            .unwrap();
            let out = cwrap(&policy, dir.path(), Path::new("/usr"))
                .args(["image", "build"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", text(&out.stderr));
            (dir, policy)
        })
        .1
}

fn cwrap(config: &Path, state: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cwrap"));
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("CWRAP_CONFIG_DIR", config)
        .env("CWRAP_STATE_DIR", state.join("state"))
        .env("CWRAP_UNLISTED", "leaked");
    command
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

struct Env {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Env {
    /// `None` skips the test when end-to-end checks are not requested.
    fn new() -> Option<Self> {
        if std::env::var_os("CWRAP_E2E").is_none_or(|v| v != "1") {
            eprintln!("skipped: set CWRAP_E2E=1");
            return None;
        }
        config();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("sub")).unwrap();
        let mut git = Command::new("git");
        git.args(["init", "-q"]).arg(&repo);
        assert!(git.status().unwrap().success());
        Some(Self { dir, repo })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = cwrap(config(), self.dir.path(), &self.repo);
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn sh(&self, script: &str) -> String {
        self.ok(&["--", "sh", "-c", script])
    }

    fn status(&self) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["status", "--format", "json"])).unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let out = self.run(&["purge", "--yes", "--force"]);
        if !out.status.success() {
            eprintln!("purge failed: {}", text(&out.stderr));
        }
    }
}

#[test]
fn doctor_accepts_the_runtime() {
    let Some(env) = Env::new() else { return };
    let checks: serde_json::Value =
        serde_json::from_str(&env.ok(&["doctor", "--format", "json"])).unwrap();
    for check in checks.as_array().unwrap() {
        eprintln!("{}: {}", check["name"], check["detail"]);
        assert_eq!(check["level"], "ok", "{check}");
    }
}

#[test]
fn default_workspace_is_isolated_and_can_edit_the_repository() {
    let Some(env) = Env::new() else { return };
    fs::write(env.repo.join("from-host"), "hello\n").unwrap();
    // Before any guest write: a fresh mount reports root as the owner.
    assert_eq!(env.sh("git status --short"), "?? from-host\n");
    let report = env.sh(
        "cat from-host; echo guest > from-guest; id -un; ls /sys/class/net; \
         grep CapBnd /proc/self/status; git status --short; env; \
         ls -A $HOME; grep -cE 'virtiofs|/Users' /proc/mounts; \
         curl -sm 5 https://1.1.1.1 >/dev/null; echo curl=$?",
    );
    eprintln!("{report}");
    assert_eq!(
        fs::read_to_string(env.repo.join("from-guest")).unwrap(),
        "guest\n"
    );
    let lines: Vec<&str> = report.lines().collect();
    assert_eq!(lines[..3], ["hello", "agent", "lo"]);
    assert!(lines.contains(&"CapBnd:\t0000000000000000"));
    assert!(lines.contains(&"?? from-guest"));
    assert!(lines.contains(&"1"), "only the repository is shared");
    assert!(lines.contains(&"curl=7"));
    assert!(!report.contains("CWRAP_UNLISTED") && !report.contains("SSH_AUTH_SOCK"));
    assert!(!report.contains(".ssh"));

    for agent in ["claude", "codex", "pi"] {
        assert!(!env.ok(&["run", agent, "--version"]).trim().is_empty());
    }
    let sub = env.repo.join("sub");
    let out = env
        .command(&["--", "pwd"])
        .current_dir(sub)
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout), "/workspace/sub\n");
}

#[test]
fn agent_profile_has_network_and_forwards_the_ssh_agent() {
    let Some(env) = Env::new() else { return };
    // A throwaway agent, so the user's keys are never touched. The socket
    // path must stay below the 104-byte limit.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (key, socket) = (dir.path().join("key"), dir.path().join("sock"));
    let mut agent = Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&socket)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    while !socket.exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let keygen = ["-q", "-t", "ed25519", "-N", "", "-C", "cwrap-e2e", "-f"];
    Command::new("ssh-keygen")
        .args(keygen)
        .arg(&key)
        .status()
        .unwrap();
    let mut add = Command::new("ssh-add");
    add.arg("-q").arg(&key).env("SSH_AUTH_SOCK", &socket);
    assert!(add.status().unwrap().success());

    let run = |args: &[&str]| {
        let out = env.command(args).env("SSH_AUTH_SOCK", &socket).output();
        out.unwrap()
    };
    let probe =
        "curl -sSm 20 -o /dev/null -w '%{http_code}\n' https://registry.npmjs.org/; ssh-add -l";
    let out = run(&[
        "exec",
        "--profile",
        "agent",
        "--ssh",
        "--",
        "sh",
        "-c",
        probe,
    ]);
    // The socket needs its permissions again after every start.
    run(&["stop"]);
    let again = run(&["--", "ssh-add", "-l"]);
    let _ = agent.kill();
    let _ = agent.wait();

    let report = text(&out.stdout) + &text(&out.stderr);
    assert!(report.starts_with("200\n"), "{report}");
    assert!(report.contains("cwrap-e2e"), "{report}");
    assert!(text(&again.stdout).contains("cwrap-e2e"), "{again:?}");
}

#[test]
fn host_only_network_has_no_external_access() {
    let Some(env) = Env::new() else { return };
    let probe = "ls /sys/class/net; curl -sm 4 https://1.1.1.1 >/dev/null; echo curl=$?";
    let args = ["exec", "--profile", "host-only", "--", "sh", "-c", probe];
    assert_eq!(env.ok(&args), "eth0\nlo\ncurl=28\n");
}

#[test]
fn custom_profile_applies_mounts_masks_and_variables() {
    let Some(env) = Env::new() else { return };
    let probe = "cat /opt/shared/note; echo x 2>/dev/null >/opt/shared/new || echo read-only; \
                 wc -c </etc/hostname; echo $CWRAP_POLICY_VAR; grep CapBnd /proc/self/status";
    let out = env
        .command(&["exec", "--profile", "extra", "--", "sh", "-c", probe])
        .env("CWRAP_POLICY_VAR", "forwarded")
        .output()
        .unwrap();
    let report = text(&out.stdout);
    let lines: Vec<&str> = report.lines().collect();
    assert_eq!(lines[..4], ["read me", "read-only", "0", "forwarded"]);
    assert_ne!(lines[4], "CapBnd:\t0000000000000000");
    assert!(
        !env.ok(&["status", "--format", "json"])
            .contains("forwarded")
    );
}

#[test]
fn state_survives_restart_and_rebuild_but_not_reset() {
    let Some(env) = Env::new() else { return };
    env.sh("echo kept > ~/state; echo lost > /tmp/scratch");
    let first = env.status()["container"].clone();
    env.ok(&["stop"]);
    assert_eq!(env.status()["state"], "stopped");
    assert_eq!(env.sh("cat ~/state"), "kept\n");
    assert_eq!(env.status()["container"], first);

    env.ok(&["rebuild"]);
    assert_ne!(env.status()["container"], first);
    assert_eq!(
        env.sh("cat ~/state; test -e /tmp/scratch || echo gone"),
        "kept\ngone\n"
    );

    env.ok(&["reset", "--yes"]);
    assert_eq!(env.sh("test -e ~/state || echo gone"), "gone\n");
    env.ok(&["purge", "--yes"]);
    assert_eq!(env.status()["state"], "missing");
}

#[test]
fn failures_preserve_the_container() {
    let Some(env) = Env::new() else { return };
    env.sh("echo kept > ~/state");
    let out = env.run(&["--", "sh", "-c", "exit 42"]);
    assert_eq!(out.status.code(), Some(42));
    let out = env.run(&["run", "no-such-agent"]);
    assert_eq!(out.status.code(), Some(127));

    fs::create_dir(env.repo.join("image")).unwrap();
    let file = env.repo.join("image/Containerfile");
    fs::write(env.repo.join("image/marker"), "mine\n").unwrap();
    let base = "docker.io/library/alpine:3.22";
    fs::write(&file, format!("FROM {base}\nRUN exit 3\n")).unwrap();
    env.ok(&[
        "project",
        "register",
        "--containerfile",
        "image/Containerfile",
    ]);
    let before = env.status()["container"].clone();
    assert_eq!(env.run(&["rebuild", "--build"]).status.code(), Some(125));
    assert_eq!(env.status()["container"], before);
    assert_eq!(env.sh("cat ~/state"), "kept\n");

    // The same registration works once the Containerfile is fixed.
    fs::write(&file, format!("FROM {base}\nCOPY marker /etc/marker\n")).unwrap();
    env.ok(&[
        "project",
        "register",
        "--containerfile",
        "image/Containerfile",
    ]);
    env.ok(&["rebuild", "--build"]);
    assert_eq!(env.sh("cat /etc/marker ~/state"), "mine\nkept\n");

    // A registered image is resolved and pinned at registration.
    env.ok(&["project", "register", "--image", base]);
    assert!(env.ok(&["project", "show"]).contains("digest = \"sha256:"));
    env.ok(&["rebuild"]);
    assert_eq!(env.sh("test -e /etc/marker || cat ~/state"), "kept\n");
}

#[test]
fn terminal_and_signals_reach_the_guest() {
    let Some(env) = Env::new() else { return };
    env.ok(&["start"]);
    // `script` provides a terminal, so cwrap must allocate one in the guest.
    let out = Command::new("/usr/bin/script")
        .args(["-q", "/dev/null", env!("CARGO_BIN_EXE_cwrap")])
        .args(["--", "sh", "-c", "tty; echo $TERM"])
        .current_dir(&env.repo)
        .env("CWRAP_CONFIG_DIR", config())
        .env("CWRAP_STATE_DIR", env.dir.path().join("state"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let report = text(&out.stdout);
    assert!(report.contains("/dev/pts/"), "{report}");
    assert!(report.contains("xterm-256color"), "{report}");

    let script = "trap 'exit 9' TERM; echo ready; while :; do sleep 0.1; done";
    let mut child = env
        .command(&["--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let refused = env.run(&["rebuild"]);
    assert!(text(&refused.stderr).contains("session is active"));
    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(9));
}
