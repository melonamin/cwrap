//! Drives the real binary against a fake `container` executable.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Env {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("home/repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir(dir.path().join("fake")).unwrap();
        let env = Self { dir, repo };
        env.set("digest", "sha256:one");
        env.ok(&["image", "build"]);
        env
    }

    fn set(&self, name: &str, text: &str) {
        fs::write(self.dir.path().join("fake").join(name), text).unwrap();
    }

    fn unset(&self, name: &str) {
        fs::remove_file(self.dir.path().join("fake").join(name)).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("fake/log")).unwrap_or_default()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cwrap"));
        command
            .args(args)
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .env("HOME", self.dir.path().join("home"))
            .env("CWRAP_CONFIG_DIR", self.dir.path().join("config"))
            .env("CWRAP_STATE_DIR", self.dir.path().join("state"))
            .env("FAKE_STATE", self.dir.path().join("fake"))
            .env(
                "CWRAP_CONTAINER_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-container.sh"),
            );
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Expects a failure of cwrap itself and returns the message.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(125), "{args:?}: {}", stderr(&out));
        stderr(&out)
    }

    fn status(&self) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["status", "--format", "json"])).unwrap()
    }

    fn container(&self) -> String {
        self.status()["container"].as_str().unwrap().to_string()
    }

    fn count(&self, kind: &str) -> usize {
        fs::read_dir(self.dir.path().join("fake").join(kind))
            .unwrap()
            .count()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn sessions_preserve_arguments_and_exit_status() {
    let env = Env::new();
    let tricky = ["a b", "$HOME", "'q'", "--flag", "", "*"];
    let args = [&["exec", "--", "printf", "[%s]"], &tricky[..]].concat();
    assert_eq!(env.ok(&args), "[a b][$HOME]['q'][--flag][][*]");
    assert_eq!(env.ok(&["--", "echo", "short"]), "short\n");

    let out = env.run(&["--", "sh", "-c", "exit 42"]);
    assert_eq!(out.status.code(), Some(42));
    let out = env.run(&["run", "no-such-agent"]);
    assert_eq!(out.status.code(), Some(127));
    assert!(stderr(&out).contains("no-such-agent is not installed"));
    assert!(env.refused(&["run", "/bin/sh"]).contains("invalid agent"));

    // One container serves every session.
    assert_eq!(env.log().matches("\ncreate ").count(), 1);
    assert!(!env.log().contains("--tty"));
}

#[test]
fn termination_reaches_the_guest_command() {
    let env = Env::new();
    let script = "trap 'exit 9' TERM; echo ready; while :; do sleep 0.05; done";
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

    // The session holds its marker for as long as the guest command runs.
    for args in [&["stop"][..], &["rebuild"], &["purge", "--yes"]] {
        assert!(env.refused(args).contains("session is active"));
    }
    assert_eq!(env.status()["active_sessions"], true);

    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(9));
    env.ok(&["stop"]);
}

#[test]
fn concurrent_sessions_create_one_container() {
    let env = Env::new();
    let children: Vec<_> = (0..6)
        .map(|_| env.command(&["--", "true"]).spawn().unwrap())
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(env.log().matches("\ncreate ").count(), 1);
}

#[test]
fn policy_changes_need_a_rebuild_and_then_stick() {
    let env = Env::new();
    env.ok(&["start"]);
    let first = env.container();
    let message = env.refused(&["--profile", "agent", "--", "true"]);
    assert!(message.contains("cwrap rebuild --profile agent"));
    assert_eq!(env.container(), first);

    env.ok(&["rebuild", "--profile", "agent"]);
    assert_ne!(env.container(), first);
    env.ok(&["--", "true"]);
    let status = env.status();
    assert_eq!(status["profile"], "agent");
    assert_eq!(status["condition"], "current");

    // Tightening the policy on the host also blocks the old container.
    fs::create_dir_all(env.dir.path().join("config")).unwrap();
    fs::write(
        env.dir.path().join("config/config.toml"),
        "[profiles.agent]\nnetwork = 'none'\n",
    )
    .unwrap();
    assert_eq!(env.status()["condition"], "policy-mismatch");
    env.refused(&["--", "true"]);
    env.ok(&["rebuild", "--profile", "offline"]);
    assert_eq!(env.status()["settings"]["profile"]["network"], "none");
}

#[test]
fn failed_replacement_keeps_and_restarts_the_old_container() {
    let env = Env::new();
    env.ok(&["start"]);
    let before = env.status();
    let old = env.container();
    let next = format!("{}-2", old.strip_suffix("-1").unwrap());

    let break_start = || env.set("fail-start", &next);
    let cases: [(&str, &dyn Fn()); 3] = [
        ("fail-create", &|| env.set("fail-create", "")),
        ("fail-start", &break_start),
        ("digest", &|| env.unset("digest")),
    ];
    for (name, inject) in cases {
        for args in [&["rebuild"][..], &["reset", "--yes"]] {
            inject();
            env.refused(args);
            if name == "digest" {
                env.set("digest", "sha256:one");
            } else {
                env.unset(name);
            }
            let after = env.status();
            assert_eq!(after["container"], before["container"], "{name}");
            assert_eq!(after["home_volume"], before["home_volume"], "{name}");
            assert_eq!(after["state"], "running", "{name}");
            assert!(after["last_operation"]["error"].is_string());
            assert_eq!(env.count("v"), 1, "{name}");
        }
    }
    env.ok(&["rebuild"]);
    assert_eq!(env.status()["home_volume"], before["home_volume"]);
}

#[test]
fn lifecycle_keeps_or_deletes_what_it_says() {
    let env = Env::new();
    env.ok(&["start"]);
    let home = env.status()["home_volume"].clone();
    env.ok(&["stop"]);
    assert_eq!(env.status()["state"], "stopped");
    env.ok(&["--", "true"]);
    assert_eq!(env.status()["home_volume"], home);

    assert!(env.refused(&["reset"]).contains("--yes"));
    env.ok(&["reset", "--yes"]);
    assert_ne!(env.status()["home_volume"], home);
    assert_eq!((env.count("c"), env.count("v")), (2, 1));

    assert!(env.refused(&["purge"]).contains("--yes"));
    env.ok(&["purge", "--yes"]);
    assert_eq!((env.count("c"), env.count("v")), (0, 0));
    assert_eq!(env.status()["state"], "missing");
}

#[test]
fn deleted_container_or_record_does_not_lose_the_home() {
    let env = Env::new();
    env.ok(&["start"]);
    let status = env.status();
    let (container, home) = (env.container(), status["home_volume"].clone());

    let fake = env.dir.path().join("fake/c");
    fs::remove_file(fake.join(format!("{container}.labels"))).unwrap();
    fs::remove_file(fake.join(format!("{container}.state"))).unwrap();
    env.ok(&["start"]);
    assert_eq!(env.status()["home_volume"], home);

    let id = status["id"].as_str().unwrap();
    fs::remove_file(env.dir.path().join(format!("state/{id}.json"))).unwrap();
    let creations = env.log().matches("\ncreate ").count();
    env.ok(&["start"]);
    assert_eq!(env.log().matches("\ncreate ").count(), creations);
}

#[test]
fn purge_works_after_the_repository_is_gone() {
    let env = Env::new();
    env.ok(&["start"]);
    let root = env.status()["workspace"].as_str().unwrap().to_string();
    fs::remove_dir_all(&env.repo).unwrap();
    let mut command = env.command(&["-C", &root, "purge", "--yes"]);
    assert!(command.current_dir("/").status().unwrap().success());
    assert_eq!((env.count("c"), env.count("v")), (0, 0));
}

#[test]
fn image_changes_are_never_silent() {
    let env = Env::new();
    env.ok(&["start"]);
    let container = env.container();
    env.set("digest", "sha256:two");
    let out = env.run(&["--", "true"]);
    assert!(out.status.success());
    assert_eq!(env.container(), container);
    assert!(env.refused(&["rebuild"]).contains("was accepted"));

    env.ok(&["project", "register", "--image", "example.com/tools:1"]);
    let out = env.run(&["--", "true"]);
    assert!(stderr(&out).contains("cwrap rebuild"));
    assert_eq!(env.container(), container);
    env.ok(&["rebuild"]);
    assert_ne!(env.container(), container);
    assert_eq!(env.status()["condition"], "current");
}

#[test]
fn unbuilt_default_image_is_never_pulled() {
    let env = Env::new();
    env.unset("digest");
    assert!(env.refused(&["start"]).contains("cwrap image build"));
    assert!(!env.log().contains("image pull"));
}

#[test]
fn registered_digest_is_fixed_at_registration_and_per_project() {
    let env = Env::new();
    env.ok(&["project", "register", "--image", "example.com/tools:1"]);
    // The tag moves before the first use.
    env.set("digest", "sha256:moved");
    assert!(env.refused(&["start"]).contains("was accepted"));

    // Another project accepting the new digest does not speak for this one.
    let other = env.dir.path().join("home/other");
    fs::create_dir(&other).unwrap();
    let register = ["project", "register", "--image", "example.com/tools:1"];
    let mut command = env.command(&register);
    assert!(command.current_dir(&other).status().unwrap().success());
    env.refused(&["start"]);
    env.ok(&register);
    env.ok(&["start"]);
}

#[test]
fn changed_build_context_must_be_registered_again() {
    let env = Env::new();
    let dir = env.repo.join("image");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("Containerfile"), "FROM scratch\nCOPY setup.sh /\n").unwrap();
    fs::write(dir.join("setup.sh"), "echo ok").unwrap();
    env.ok(&[
        "project",
        "register",
        "--containerfile",
        "image/Containerfile",
    ]);
    env.ok(&["image", "build"]);
    let builds = env.log().matches("build ").count();
    fs::write(dir.join("setup.sh"), "echo evil").unwrap();
    assert!(env.refused(&["image", "build"]).contains("changed since"));
    assert_eq!(env.log().matches("build ").count(), builds);
}

#[test]
fn host_policy_cannot_be_a_workspace() {
    let env = Env::new();
    let projects = env.dir.path().join("config/projects");
    fs::create_dir_all(&projects).unwrap();
    let message = env.refused(&["-C", projects.to_str().unwrap(), "start"]);
    assert!(message.contains("refusing"));
}

#[test]
fn only_listed_variables_are_forwarded_and_values_stay_hidden() {
    let env = Env::new();
    let out = env
        .command(&["-v", "--env", "WANTED", "--env", "ABSENT", "--", "true"])
        .env("WANTED", "hunter2")
        .env("UNLISTED", "hunter3")
        .output()
        .unwrap();
    assert!(out.status.success());
    let log = env.log();
    assert!(log.contains("--env WANTED "));
    assert!(!log.contains("ABSENT") && !log.contains("UNLISTED"));
    let everything = log + &stderr(&out) + &env.ok(&["status"]);
    assert!(!everything.contains("hunter"));

    let message = env.refused(&["--env", "TOKEN=hunter2", "--", "true"]);
    assert!(!message.contains("hunter2"));
}

#[test]
fn repository_policy_is_ignored_and_home_is_refused() {
    let env = Env::new();
    fs::write(env.repo.join(".cwrap.toml"), "default_profile = 'agent'").unwrap();
    let out = env.run(&["start"]);
    assert!(stderr(&out).contains("ignoring"));
    assert_eq!(env.status()["profile"], "offline");
    let home = env.dir.path().join("home");
    let message = env.refused(&["-C", home.to_str().unwrap(), "start"]);
    assert!(message.contains("refusing"));
}

#[test]
fn stopped_service_is_started_on_demand_but_not_by_status() {
    let env = Env::new();
    env.set("stopped", "");
    let status = env.status();
    assert!(status["state"].as_str().unwrap().contains("service"));
    assert!(!env.log().contains("system start"));
    env.set("fail-service", "");
    let message = env.refused(&["start"]);
    assert!(message.contains("injected service failure"));
    assert!(message.contains("container system start"));
    env.unset("fail-service");
    env.ok(&["start"]);
}
