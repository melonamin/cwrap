//! Persistent workspace containers: create, reuse, replace and remove.
//!
//! Network, SSH, mounts and capabilities are fixed when a container is
//! created, so a policy change is refused until the user asks for a rebuild.
//! Replacements start before the old container is deleted.

use std::fs::File;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::config::{
    Capabilities, GUEST_HOME, Global, Network, Profile, Project, Store, check_env_name,
};
use crate::image::{self, Resolved};
use crate::runtime::{Container, Runtime, strings};
use crate::state::{Operation, Record, Selection, StateDir, keep_across_exec, unix_now};
use crate::workspace::{GUEST_ROOT, Workspace, hex_digest};

const LABEL_WORKSPACE: &str = "cwrap.workspace";
const LABEL_SPEC: &str = "cwrap.spec";
const LABEL_IMAGE: &str = "cwrap.image-digest";
const LABEL_VOLUME: &str = "cwrap.volume";
const HOST_ONLY_NETWORK: &str = "cwrap-host-only";
const GUEST_SSH_SOCKET: &str = "/var/host-services/ssh-auth.sock";

/// The `agent` user of the default image. virtiofs maps any guest UID to the
/// macOS user on the workspace mount.
const GUEST_ID: &str = "1000";

/// Reports a missing command as 127, which `container exec` does not.
const TRAMPOLINE: &str = r#"command -v -- "$1" >/dev/null 2>&1 || {
  echo "cwrap: $1 is not installed in the workspace image $0" >&2; exit 127; }
exec "$@""#;
const SHELL: &str = "command -v bash >/dev/null 2>&1 && exec bash; exec sh";

/// Command-line overrides of the policy profile.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub profile: Option<String>,
    pub network: Option<Network>,
    pub ssh: bool,
}

/// Everything fixed at creation. The hash of this struct detects drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Spec {
    pub root: PathBuf,
    pub cpus: u32,
    pub memory: String,
    pub profile: Profile,
}

impl Spec {
    fn hash(&self) -> Result<String> {
        // Forwarded variables are chosen per session, not at creation.
        let mut fixed = self.clone();
        fixed.profile.env.clear();
        Ok(hex_digest(&serde_json::to_vec(&fixed)?)[..16].to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Condition {
    Missing,
    Current,
    /// A newer image is accepted; the container keeps its own.
    ImageOutdated,
    /// Policy differs from the container; sessions are refused.
    PolicyMismatch,
}

pub enum GuestCommand {
    Shell,
    Run(Vec<String>),
}

pub struct Session {
    pub operation: String,
    pub command: GuestCommand,
    pub env: Vec<String>,
    pub tty: bool,
}

pub struct Manager<'a> {
    pub rt: &'a Runtime,
    pub store: &'a Store,
    pub workspace: &'a Workspace,
    pub state: StateDir,
    pub global: Global,
    pub project: Option<Project>,
}

pub struct Found {
    pub active: Option<Container>,
    /// Remains of an interrupted replacement.
    pub leftovers: Vec<Container>,
}

struct Plan {
    selection: Option<Selection>,
    profile_name: String,
    spec: Spec,
}

impl Manager<'_> {
    fn label(&self) -> String {
        format!("{LABEL_WORKSPACE}={}", self.workspace.id)
    }

    /// CLI overrides win over the choice stored with the container, which
    /// wins over project and global policy.
    fn plan(&self, record: &Record, overrides: &Overrides) -> Result<Plan> {
        let policy = self
            .project
            .as_ref()
            .and_then(|p| p.profile.clone())
            .unwrap_or_else(|| self.global.default_profile.clone());
        let given = overrides.profile.is_some() || overrides.network.is_some() || overrides.ssh;
        let mut selection = record.selection.clone();
        if given {
            // Naming a profile discards earlier network and SSH overrides.
            let base = match (&overrides.profile, selection) {
                (None, Some(stored)) => stored,
                (name, _) => Selection {
                    profile: name.clone().unwrap_or_else(|| policy.clone()),
                    network: None,
                    ssh: false,
                },
            };
            selection = Some(Selection {
                profile: base.profile,
                network: overrides.network.or(base.network),
                ssh: overrides.ssh || base.ssh,
            });
        }
        let profile_name = selection.as_ref().map_or(policy, |s| s.profile.clone());
        let mut profile = self.global.profile(&profile_name)?;
        if let Some(selection) = &selection {
            profile.network = selection.network.unwrap_or(profile.network);
            profile.ssh |= selection.ssh;
        }
        let project = self.project.as_ref();
        Ok(Plan {
            selection,
            profile_name,
            spec: Spec {
                root: self.workspace.root.clone(),
                cpus: project.and_then(|p| p.cpus).unwrap_or(self.global.cpus),
                memory: project
                    .and_then(|p| p.memory.clone())
                    .unwrap_or_else(|| self.global.memory.clone()),
                profile,
            },
        })
    }

    pub fn find(&self, record: &Record) -> Result<Found> {
        let mut all = self.rt.containers(&self.label())?;
        let index = match &record.container {
            Some(name) => all.iter().position(|c| c.id == *name),
            None => None,
        };
        let active = match (index, all.len()) {
            (Some(index), _) => Some(all.swap_remove(index)),
            (None, 0) => None,
            // The record is missing or stale; labels still identify it.
            (None, 1) => all.pop(),
            (None, _) => bail!(
                "several containers belong to this workspace and none is recorded as active: {}\n\
                 delete the unwanted ones with `container delete`, or run `cwrap purge`",
                names(&all)
            ),
        };
        Ok(Found {
            active,
            leftovers: all,
        })
    }

    fn condition(&self, active: Option<&Container>, plan: &Plan) -> Result<Condition> {
        let Some(container) = active else {
            return Ok(Condition::Missing);
        };
        if container.label(LABEL_SPEC) != Some(plan.spec.hash()?.as_str()) {
            return Ok(Condition::PolicyMismatch);
        }
        let accepted = image::accepted_digest(self.store, self.project.as_ref(), self.workspace)?;
        if accepted.as_deref() != container.label(LABEL_IMAGE) {
            return Ok(Condition::ImageOutdated);
        }
        Ok(Condition::Current)
    }

    /// Starts the workspace container, creating it when it is missing.
    fn ensure_running(&self, overrides: &Overrides) -> Result<(Container, Plan)> {
        let mut record = self.state.load()?;
        let plan = self.plan(&record, overrides)?;
        let found = self.find(&record)?;
        if !found.leftovers.is_empty() {
            eprintln!(
                "cwrap: leftover containers from an interrupted operation: {}; `cwrap rebuild` removes them",
                names(&found.leftovers)
            );
        }
        let condition = self.condition(found.active.as_ref(), &plan)?;
        match condition {
            Condition::PolicyMismatch => bail!(
                "the workspace container was created with different settings than the requested ones:\n{}\n\
                 run `cwrap rebuild{}` to replace it; the agent home volume is kept",
                describe(&plan.profile_name, &plan.spec),
                flags(overrides)
            ),
            Condition::ImageOutdated => {
                eprintln!("cwrap: a different image is accepted; `cwrap rebuild` switches to it");
            }
            Condition::Missing | Condition::Current => {}
        }
        let container = if let Some(container) = found.active {
            if !container.is_running() {
                self.start_container(&container.id, plan.spec.profile.ssh)?;
            }
            record.container = Some(container.id.clone());
            container
        } else {
            let image = self.resolve_image()?;
            let volume = self.home_volume(&record)?;
            let generation = self.next_generation(&record, &[]);
            let volume_name =
                volume.unwrap_or_else(|| format!("{}-home-{generation}", self.workspace.name));
            self.prepare_volume(&volume_name, &image)?;
            let name = self.create(generation, &volume_name, &image, &plan)?;
            self.commit(&mut record, generation, &name, &volume_name, &plan);
            self.active(&record)?
        };
        record.path.clone_from(&self.workspace.root);
        self.state.save(&record)?;
        Ok((container, plan))
    }

    fn active(&self, record: &Record) -> Result<Container> {
        self.find(record)?
            .active
            .context("the new container disappeared")
    }

    fn commit(&self, record: &mut Record, generation: u64, name: &str, volume: &str, plan: &Plan) {
        record.path.clone_from(&self.workspace.root);
        record.generation = generation;
        record.container = Some(name.into());
        record.volume = Some(volume.into());
        record.selection.clone_from(&plan.selection);
    }

    fn resolve_image(&self) -> Result<Resolved> {
        image::resolve(self.rt, self.store, self.project.as_ref(), self.workspace)
    }

    /// An existing home volume, so a container deleted elsewhere does not
    /// cost the agent state.
    fn home_volume(&self, record: &Record) -> Result<Option<String>> {
        let mut names = self.volumes()?;
        if let Some(name) = &record.volume
            && names.contains(name)
        {
            return Ok(Some(name.clone()));
        }
        if names.len() > 1 {
            bail!(
                "several home volumes belong to this workspace and none is recorded as active: {}\n\
                 delete the unwanted ones with `container volume delete`, or run `cwrap purge`",
                names.join(", ")
            );
        }
        Ok(names.pop())
    }

    fn volumes(&self) -> Result<Vec<String>> {
        let mine = |labels: &std::collections::BTreeMap<String, String>| {
            labels.get(LABEL_WORKSPACE) == Some(&self.workspace.id)
        };
        let volumes = self.rt.volumes()?.into_iter();
        Ok(volumes
            .filter(|v| mine(&v.configuration.labels))
            .map(|v| v.id)
            .collect())
    }

    fn next_generation(&self, record: &Record, existing: &[&Container]) -> u64 {
        let used = existing.iter().filter_map(|c| {
            let suffix = c.id.rsplit('-').next()?;
            suffix.parse::<u64>().ok()
        });
        used.chain([record.generation]).max().unwrap_or(0) + 1
    }

    /// Creates the volume when needed and gives its root to the agent. The
    /// workspace container has no capabilities, so it cannot do this itself.
    fn prepare_volume(&self, volume: &str, image: &Resolved) -> Result<()> {
        let created = !self.volumes()?.iter().any(|v| v == volume);
        if created {
            self.rt
                .change(&["volume", "create", "--label", &self.label(), volume])?;
        }
        let mount = format!("type=volume,source={volume},target={GUEST_HOME}");
        let script = format!("chown {GUEST_ID}:{GUEST_ID} {GUEST_HOME} && chmod 700 {GUEST_HOME}");
        let result = self.rt.change(&[
            "run",
            "--rm",
            "--init",
            "--network",
            "none",
            "--uid",
            "0",
            "--gid",
            "0",
            "--progress",
            "none",
            "--mount",
            &mount,
            "--entrypoint",
            "/bin/sh",
            &image.reference,
            "-c",
            &script,
        ]);
        if result.is_err() && created {
            self.discard(&["volume", "delete", volume]);
        }
        result.context("cannot prepare the agent home volume")
    }

    fn create(
        &self,
        generation: u64,
        volume: &str,
        image: &Resolved,
        plan: &Plan,
    ) -> Result<String> {
        let name = format!("{}-{generation}", self.workspace.name);
        if plan.spec.profile.network == Network::HostOnly {
            self.ensure_host_only_network()?;
        }
        check_ssh_agent(plan.spec.profile.ssh)?;
        let args = create_args(&name, self.workspace, volume, image, &plan.spec)?;
        self.rt.change_owned(&args)?;
        if let Err(e) = self.start_container(&name, plan.spec.profile.ssh) {
            self.discard(&["delete", "--force", &name]);
            return Err(e);
        }
        Ok(name)
    }

    fn start_container(&self, name: &str, ssh: bool) -> Result<()> {
        check_ssh_agent(ssh)?;
        self.rt.change(&["start", name])?;
        if ssh {
            // The forwarded socket arrives as root:root 0755. Its owner can
            // open it to the agent without any capability.
            self.rt.change(&[
                "exec",
                "--uid",
                "0",
                "--gid",
                "0",
                name,
                "chmod",
                "0666",
                GUEST_SSH_SOCKET,
            ])?;
        }
        self.rt
            .change(&["exec", name, "/bin/sh", "-c", ":"])
            .context("the workspace container started but cannot run /bin/sh")
    }

    fn ensure_host_only_network(&self) -> Result<()> {
        let networks = self.rt.networks()?;
        match networks.iter().find(|n| n.id == HOST_ONLY_NETWORK) {
            Some(n) if n.configuration.mode.as_deref() == Some("hostOnly") => Ok(()),
            Some(_) => bail!("network {HOST_ONLY_NETWORK} exists but is not host-only"),
            None => Ok(self
                .rt
                .change(&["network", "create", "--internal", HOST_ONLY_NETWORK])?),
        }
    }

    /// Best-effort removal of something this process just created.
    fn discard(&self, args: &[&str]) {
        if let Err(e) = self.rt.change(args) {
            eprintln!("cwrap: cleanup failed: {e}");
        }
    }

    /// Runs `operation` under the workspace lock and records its outcome.
    fn locked<T>(&self, operation: &str, f: impl FnOnce() -> Result<T>) -> Result<(T, File)> {
        let lock = self.state.lock()?;
        self.rt.ensure_service()?;
        let result = f();
        let mut record = self.state.load()?;
        record.path.clone_from(&self.workspace.root);
        record.last_operation = Some(Operation {
            name: operation.to_string(),
            unix_time: unix_now(),
            error: result.as_ref().err().map(|e| format!("{e:#}")),
        });
        self.state.save(&record)?;
        Ok((result?, lock))
    }

    /// Replaces this process with the guest command.
    pub fn session(&self, session: Session, overrides: &Overrides) -> Result<()> {
        for name in &session.env {
            check_env_name(name)?;
        }
        let ((container, plan, sessions), lock) = self.locked(&session.operation, || {
            let (container, plan) = self.ensure_running(overrides)?;
            // Joined under the lock, so no rebuild can slip in between.
            Ok((container, plan, self.state.join_sessions()?))
        })?;
        if session.tty {
            eprintln!("cwrap: {}", describe(&plan.profile_name, &plan.spec));
        }
        let mut env = plan.spec.profile.env.clone();
        env.extend(session.env.iter().cloned());
        env.retain(|name| {
            let set = std::env::var_os(name).is_some();
            if !set {
                eprintln!("cwrap: {name} is not set on the host; not forwarded");
            }
            set
        });
        let args = exec_args(&container, self.workspace, &session, &env);
        keep_across_exec(&sessions)?;
        drop(lock);
        Err(self.rt.replace(&args).into())
    }

    pub fn start(&self, overrides: &Overrides) -> Result<String> {
        let ((container, plan), _lock) = self.locked("start", || self.ensure_running(overrides))?;
        Ok(format!(
            "{} is running\n{}",
            container.id,
            describe(&plan.profile_name, &plan.spec)
        ))
    }

    fn exclude_sessions(&self, force: bool) -> Result<Option<File>> {
        let guard = self.state.exclude_sessions()?;
        if guard.is_none() && !force {
            bail!("a session is active in this workspace; exit it or pass --force");
        }
        Ok(guard)
    }

    pub fn stop(&self, force: bool) -> Result<String> {
        let (message, _lock) = self.locked("stop", || {
            let _guard = self.exclude_sessions(force)?;
            match self.find(&self.state.load()?)?.active {
                Some(c) if c.is_running() => {
                    self.rt.change(&["stop", &c.id])?;
                    Ok(format!("stopped {}", c.id))
                }
                Some(c) => Ok(format!("{} is already stopped", c.id)),
                None => Ok("this workspace has no container".to_string()),
            }
        })?;
        Ok(message)
    }

    /// Replaces the container, and with `new_home` also the home volume. The
    /// previous ones are deleted only after the replacement has started.
    pub fn replace(&self, overrides: &Overrides, force: bool, new_home: bool) -> Result<String> {
        let operation = if new_home { "reset" } else { "rebuild" };
        let (message, _lock) = self.locked(operation, || {
            let _guard = self.exclude_sessions(force)?;
            let mut record = self.state.load()?;
            let plan = self.plan(&record, overrides)?;
            let found = self.find(&record)?;
            let image = self.resolve_image()?;
            let old_volumes = self.volumes()?;
            let kept = if new_home {
                None
            } else {
                self.home_volume(&record)?
            };

            let existing: Vec<&Container> = found.active.iter().chain(&found.leftovers).collect();
            let mut generation = self.next_generation(&record, &existing);
            while old_volumes.contains(&format!("{}-home-{generation}", self.workspace.name)) {
                generation += 1;
            }
            let fresh = kept.is_none();
            let volume =
                kept.unwrap_or_else(|| format!("{}-home-{generation}", self.workspace.name));
            if fresh {
                self.prepare_volume(&volume, &image)?;
            }

            // Two VMs must never mount the same ext4 volume.
            let running: Vec<&&Container> = existing.iter().filter(|c| c.is_running()).collect();
            let result = running
                .iter()
                .try_for_each(|c| self.rt.change(&["stop", &c.id]))
                .map_err(anyhow::Error::from)
                .and_then(|()| self.create(generation, &volume, &image, &plan));
            let name = match result {
                Ok(name) => name,
                Err(error) => {
                    if fresh {
                        self.discard(&["volume", "delete", &volume]);
                    }
                    if let Some(old) = found.active.as_ref().filter(|c| c.is_running())
                        && let Err(e) = self.start_container(&old.id, old.configuration.ssh)
                    {
                        eprintln!("cwrap: cannot restart {}: {e:#}", old.id);
                    }
                    return Err(error.context(format!("{operation} failed; nothing was replaced")));
                }
            };
            self.commit(&mut record, generation, &name, &volume, &plan);
            self.state.save(&record)?;

            for container in existing {
                self.rt.change(&["delete", "--force", &container.id])?;
            }
            for old in old_volumes.iter().filter(|v| new_home && **v != volume) {
                self.rt.change(&["volume", "delete", old])?;
            }
            Ok(format!(
                "{name} is running\n{}",
                describe(&plan.profile_name, &plan.spec)
            ))
        })?;
        Ok(message)
    }

    /// Deletes every container and volume of this workspace.
    pub fn purge(&self, force: bool) -> Result<String> {
        let _lock = self.state.lock()?;
        self.rt.ensure_service()?;
        let _guard = self.exclude_sessions(force)?;
        let containers = self.rt.containers(&self.label())?;
        let volumes = self.volumes()?;
        for container in &containers {
            self.rt.change(&["delete", "--force", &container.id])?;
        }
        for volume in &volumes {
            self.rt.change(&["volume", "delete", volume])?;
        }
        self.state.remove()?;
        Ok(format!(
            "deleted {} container(s) and {} volume(s); the repository and project registration were kept",
            containers.len(),
            volumes.len()
        ))
    }

    /// Read-only: does not start the service or take the lock.
    pub fn status(&self) -> Result<Status> {
        let record = self.state.load()?;
        let plan = self.plan(&record, &Overrides::default())?;
        let service = self.rt.system_status()?.is_some();
        let active = if service {
            self.find(&record)?.active
        } else {
            None
        };
        let condition = service
            .then(|| self.condition(active.as_ref(), &plan))
            .transpose()?;
        let state = match (&active, service) {
            (Some(container), _) => container.status.state.clone(),
            (None, true) => "missing".into(),
            (None, false) => "unknown: the Apple container service is stopped".into(),
        };
        Ok(Status {
            workspace: self.workspace.root.clone(),
            id: self.workspace.id.clone(),
            registered: self.project.is_some(),
            container: active.as_ref().map(|c| c.id.clone()).or(record.container),
            state,
            condition,
            image: active
                .as_ref()
                .map(|c| c.configuration.image.reference.clone())
                .unwrap_or_else(|| image::reference(self.project.as_ref(), self.workspace)),
            image_digest: active.map(|c| c.configuration.image.descriptor.digest),
            home_volume: record.volume,
            active_sessions: self.state.exclude_sessions()?.is_none(),
            profile: plan.profile_name,
            settings: plan.spec,
            last_operation: record.last_operation,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub workspace: PathBuf,
    pub id: String,
    pub registered: bool,
    pub container: Option<String>,
    pub state: String,
    pub condition: Option<Condition>,
    pub image: String,
    pub image_digest: Option<String>,
    pub home_volume: Option<String>,
    pub active_sessions: bool,
    pub profile: String,
    pub settings: Spec,
    pub last_operation: Option<Operation>,
}

fn names(containers: &[Container]) -> String {
    let ids: Vec<&str> = containers.iter().map(|c| c.id.as_str()).collect();
    ids.join(", ")
}

fn check_ssh_agent(wanted: bool) -> Result<()> {
    if wanted && std::env::var_os("SSH_AUTH_SOCK").is_none() {
        bail!("SSH forwarding is enabled, but SSH_AUTH_SOCK is not set on the host");
    }
    Ok(())
}

fn flags(overrides: &Overrides) -> String {
    let mut text = String::new();
    if let Some(profile) = &overrides.profile {
        text += &format!(" --profile {profile}");
    }
    if let Some(network) = overrides.network {
        text += &format!(" --network {}", network.as_str());
    }
    if overrides.ssh {
        text += " --ssh";
    }
    text
}

/// One line with the effective exposure. Variables appear by name only.
pub fn describe(profile_name: &str, spec: &Spec) -> String {
    let profile = &spec.profile;
    let env = if profile.env.is_empty() {
        "none".to_string()
    } else {
        profile.env.join(",")
    };
    let mounts: String = profile
        .mounts
        .iter()
        .map(|m| format!(", {} -> {} (ro)", m.source.display(), m.target))
        .collect();
    format!(
        "profile {profile_name}: network {}, ssh {}, env {env}, capabilities {}, {} CPUs, {} memory, mounts {} -> {GUEST_ROOT} (rw){mounts}",
        profile.network.as_str(),
        if profile.ssh { "on" } else { "off" },
        match profile.capabilities {
            Capabilities::None => "none",
            Capabilities::Default => "default",
        },
        spec.cpus,
        spec.memory,
        spec.root.display(),
    )
}

fn create_args(
    name: &str,
    workspace: &Workspace,
    volume: &str,
    image: &Resolved,
    spec: &Spec,
) -> Result<Vec<String>> {
    let profile = &spec.profile;
    let mut args = strings(&[
        "create",
        "--name",
        name,
        "--init",
        "--uid",
        GUEST_ID,
        "--gid",
        GUEST_ID,
        "--workdir",
        GUEST_ROOT,
    ]);
    let mut push = |flag: &str, value: String| args.extend([flag.to_string(), value]);
    push("--cpus", spec.cpus.to_string());
    push("--memory", spec.memory.clone());
    for (label, value) in [
        (LABEL_WORKSPACE, workspace.id.as_str()),
        (LABEL_SPEC, &spec.hash()?),
        (LABEL_IMAGE, &image.digest),
        (LABEL_VOLUME, volume),
    ] {
        push("--label", format!("{label}={value}"));
    }
    push(
        "--network",
        match profile.network {
            Network::HostOnly => HOST_ONLY_NETWORK.to_string(),
            other => other.as_str().to_string(),
        },
    );
    push(
        "--mount",
        format!(
            "type=bind,source={},target={GUEST_ROOT}",
            workspace.root.display()
        ),
    );
    push(
        "--mount",
        format!("type=volume,source={volume},target={GUEST_HOME}"),
    );
    for mount in &profile.mounts {
        let source = mount.source.canonicalize()?;
        push(
            "--mount",
            format!(
                "type=bind,source={},target={},readonly",
                source.display(),
                mount.target
            ),
        );
    }
    if profile.capabilities == Capabilities::None {
        push("--cap-drop", "ALL".into());
    }
    for path in &profile.masked_paths {
        push("--masked-path", path.clone());
    }
    for path in &profile.read_only_paths {
        push("--read-only-path", path.clone());
    }
    push("--env", format!("HOME={GUEST_HOME}"));
    if profile.ssh {
        args.push("--ssh".into());
    }
    // The keeper holds the VM open; every session is a separate exec.
    args.extend(strings(&[
        "--entrypoint",
        "sleep",
        &image.reference,
        "infinity",
    ]));
    Ok(args)
}

fn exec_args(
    container: &Container,
    workspace: &Workspace,
    session: &Session,
    env: &[String],
) -> Vec<String> {
    let mut args = strings(&["exec", "--interactive", "--workdir", &workspace.guest_cwd]);
    if session.tty {
        args.extend(strings(&[
            "--tty",
            "--env",
            "TERM=xterm-256color",
            "--env",
            "COLORTERM=truecolor",
        ]));
    }
    // Until the workspace root changes, virtiofs reports the owner that root
    // saw while mounting it, and git refuses a repository owned by another user.
    for variable in [
        "GIT_CONFIG_COUNT=1",
        "GIT_CONFIG_KEY_0=safe.directory",
        "GIT_CONFIG_VALUE_0=/workspace",
    ] {
        args.extend(strings(&["--env", variable]));
    }
    // A bare name makes `container` read the value from the environment, so
    // it never appears in an argument list.
    for name in env {
        args.extend(["--env".to_string(), name.clone()]);
    }
    args.extend(strings(&[&container.id, "/bin/sh", "-c"]));
    match &session.command {
        GuestCommand::Shell => args.push(SHELL.into()),
        GuestCommand::Run(command) => {
            args.extend(strings(&[
                TRAMPOLINE,
                &container.configuration.image.reference,
            ]));
            args.extend(command.iter().cloned());
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(network: Network) -> Spec {
        let mut profile = Global::default().profile("offline").unwrap();
        profile.network = network;
        Spec {
            root: "/work/app".into(),
            cpus: 2,
            memory: "2G".into(),
            profile,
        }
    }

    fn args(spec: &Spec) -> Vec<String> {
        let ws = Workspace::from_canonical(spec.root.clone()).unwrap();
        let image = Resolved {
            reference: "img:1".into(),
            digest: "sha256:1".into(),
        };
        create_args("n", &ws, "vol", &image, spec).unwrap()
    }

    #[test]
    fn offline_container_exposes_only_the_repository_and_home() {
        let args = args(&spec(Network::None)).join(" ");
        assert!(args.contains("--network none"));
        assert!(args.contains("--cap-drop ALL"));
        assert!(!args.contains("--ssh"));
        assert_eq!(args.matches("--mount").count(), 2);
        assert_eq!(args.matches("--env").count(), 1);
        assert!(args.ends_with("--entrypoint sleep img:1 infinity"));
    }

    #[test]
    fn spec_hash_tracks_exposure_but_not_session_variables() {
        let base = spec(Network::None);
        let mut env = base.clone();
        env.profile.env = vec!["TOKEN".into()];
        assert_eq!(base.hash().unwrap(), env.hash().unwrap());
        assert_ne!(base.hash().unwrap(), spec(Network::Default).hash().unwrap());
        let mut ssh = base.clone();
        ssh.profile.ssh = true;
        assert_ne!(base.hash().unwrap(), ssh.hash().unwrap());
    }

    #[test]
    fn description_is_explicit_about_exposure() {
        let mut spec = spec(Network::Default);
        spec.profile.env = vec!["API_KEY".into()];
        let text = describe("agent", &spec);
        assert!(text.contains("network default") && text.contains("env API_KEY"));
        assert!(text.contains("/work/app -> /workspace (rw)"));
    }
}
