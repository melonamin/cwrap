//! cwrap runs coding agents in persistent Apple `container` VMs.

mod cli;
mod config;
mod doctor;
mod image;
mod lifecycle;
mod runtime;
mod state;
mod workspace;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};

use cli::{Cli, Command, Format, ImageCommand, ProjectCommand, SessionArgs};
use config::{ImageSource, Project, Store};
use image::BuildOptions;
use lifecycle::{GuestCommand, Manager, Session, Status, describe};
use runtime::Runtime;
use state::StateDir;
use workspace::Workspace;

/// Marks a failure of cwrap itself, as opposed to the guest command.
const EXIT_CWRAP: u8 = 125;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("cwrap: {e:#}");
            ExitCode::from(EXIT_CWRAP)
        }
    }
}

struct Paths {
    config: PathBuf,
    state: PathBuf,
    /// Must never become visible in a guest through a mount.
    protected: Vec<PathBuf>,
}

fn paths() -> Result<Paths> {
    let home = std::env::home_dir().context("cannot find the home directory")?;
    let dir = |variable: &str, default: &str| {
        std::env::var_os(variable).map_or_else(|| home.join(default), PathBuf::from)
    };
    let config = dir("CWRAP_CONFIG_DIR", ".config/cwrap");
    let state = dir("CWRAP_STATE_DIR", ".local/state/cwrap");
    if !config.is_absolute() || !state.is_absolute() {
        bail!("CWRAP_CONFIG_DIR and CWRAP_STATE_DIR must be absolute");
    }
    let protected = vec![
        home.clone(),
        home.join(".ssh"),
        config.clone(),
        state.clone(),
    ];
    Ok(Paths {
        config,
        state,
        protected,
    })
}

fn run(cli: Cli) -> Result<ExitCode> {
    if cli.has_misplaced_flags() {
        bail!("policy options go after the subcommand, as in `cwrap run --profile agent claude`");
    }
    let command = cli.command.unwrap_or(Command::Exec(cli.exec));
    if let Command::Completions { shell } = command {
        clap_complete::generate(shell, &mut Cli::command(), "cwrap", &mut std::io::stdout());
        return Ok(ExitCode::SUCCESS);
    }

    let paths = paths()?;
    let bin = std::env::var_os("CWRAP_CONTAINER_BIN").unwrap_or_else(|| "container".into());
    let rt = Runtime::new(bin.into(), cli.verbose);
    let store = Store::new(paths.config, paths.protected.clone());
    if let Command::Doctor { format } = command {
        return doctor(&rt, &store, format);
    }

    let cwd = std::env::current_dir()?;
    let workspace = match &cli.workspace {
        // A deleted repository still has a container and a volume to purge.
        Some(path)
            if matches!(command, Command::Purge(_)) && path.is_absolute() && !path.exists() =>
        {
            Workspace::from_canonical(path.clone())?
        }
        explicit => Workspace::resolve(explicit.as_deref(), &cwd, &paths.protected)?,
    };
    for path in workspace.ignored_policy_files() {
        eprintln!(
            "cwrap: ignoring {}; policy is only read from the host configuration",
            path.display()
        );
    }
    let manager = Manager {
        rt: &rt,
        store: &store,
        workspace: &workspace,
        state: StateDir::new(paths.state, &workspace.id)?,
        global: store.global()?,
        project: store.project(&workspace)?,
    };

    match command {
        Command::Run { session, command } => {
            let agent = &command[0];
            check_agent(agent)?;
            let operation = format!("run {agent}");
            start_session(&manager, session, operation, GuestCommand::Run(command))?;
        }
        Command::Shell { session } => {
            start_session(&manager, session, "shell".into(), GuestCommand::Shell)?;
        }
        Command::Exec(args) => {
            let command = GuestCommand::Run(args.command);
            start_session(&manager, args.session, "exec".into(), command)?;
        }
        Command::Start { profile } => println!("{}", manager.start(&profile.into())?),
        Command::Stop(args) => println!("{}", manager.stop(args.force)?),
        Command::Rebuild {
            profile,
            force,
            build,
        } => {
            if build {
                build_image(&manager, &BuildOptions::default())?;
            }
            println!("{}", manager.replace(&profile.into(), force.force, false)?);
        }
        Command::Reset { profile, confirm } => {
            confirmed(confirm.yes, "Delete the agent home and start over?")?;
            let force = confirm.force.force;
            println!("{}", manager.replace(&profile.into(), force, true)?);
        }
        Command::Purge(confirm) => {
            confirmed(confirm.yes, "Delete the container and the agent home?")?;
            println!("{}", manager.purge(confirm.force.force)?);
        }
        Command::Status { format } => print_status(&manager.status()?, format)?,
        Command::Image(ImageCommand::Build(args)) => build_image(
            &manager,
            &BuildOptions {
                cpus: args.cpus,
                memory: args.memory,
                no_cache: args.no_cache,
            },
        )?,
        Command::Project(command) => project(&manager, command)?,
        Command::Doctor { .. } | Command::Completions { .. } => unreachable!("handled above"),
    }
    Ok(ExitCode::SUCCESS)
}

fn check_agent(name: &str) -> Result<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !name.chars().all(valid) {
        bail!("invalid agent name {name:?}; use `cwrap exec -- <command>` for other commands");
    }
    Ok(())
}

fn start_session(
    manager: &Manager,
    args: SessionArgs,
    operation: String,
    command: GuestCommand,
) -> Result<()> {
    if manager.workspace.is_linked_worktree() {
        eprintln!(
            "cwrap: this is a linked Git worktree or submodule; its Git data is outside the mount, so git will not work in the guest"
        );
    }
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let session = Session {
        operation,
        command,
        env: args.env,
        tty,
    };
    manager.session(session, &args.profile.into())
}

fn build_image(manager: &Manager, options: &BuildOptions) -> Result<()> {
    manager.rt.ensure_service()?;
    let project = manager.project.as_ref();
    let built = image::build(
        manager.rt,
        manager.store,
        project,
        manager.workspace,
        options,
    )?;
    println!("built {} {}", built.reference, built.digest);
    Ok(())
}

fn project(manager: &Manager, command: ProjectCommand) -> Result<()> {
    let ProjectCommand::Register {
        image,
        containerfile,
        default_image,
        profile,
        cpus,
        memory,
    } = command
    else {
        match &manager.project {
            Some(project) => print!("{}", toml::to_string_pretty(project)?),
            None => bail!(
                "{} is not registered; it uses the default policy",
                manager.workspace.root.display()
            ),
        }
        return Ok(());
    };

    let mut project = manager.project.clone().unwrap_or(Project {
        path: manager.workspace.root.clone(),
        profile: None,
        cpus: None,
        memory: None,
        image: None,
    });
    if let Some(name) = profile {
        manager.global.profile(&name)?;
        project.profile = Some(name);
    }
    if let Some(memory) = memory {
        config::check_memory(&memory)?;
        project.memory = Some(memory);
    }
    project.cpus = cpus.or(project.cpus);
    if let Some(reference) = image {
        image::check_reference(&reference)?;
        manager.store.record_image(&reference, None)?;
        project.image = Some(ImageSource::Reference { reference });
    } else if let Some(path) = containerfile {
        project.image = Some(image::containerfile_source(&path)?);
    } else if default_image {
        project.image = None;
    }
    let path = manager.store.save_project(manager.workspace, &project)?;
    println!("registered in {}", path.display());
    Ok(())
}

fn confirmed(yes: bool, question: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("this deletes agent state; pass --yes to confirm");
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !answer.trim().eq_ignore_ascii_case("y") {
        bail!("cancelled");
    }
    Ok(())
}

fn doctor(rt: &Runtime, store: &Store, format: Format) -> Result<ExitCode> {
    let checks = doctor::run(rt, store);
    if format == Format::Json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
    } else {
        for check in &checks {
            let level = format!("{:?}", check.level).to_lowercase();
            println!("{level:<5} {:<13} {}", check.name, check.detail);
            if let Some(fix) = check.fix {
                println!("      {:<13} {fix}", "");
            }
        }
    }
    let failed = checks.iter().any(|c| c.level == doctor::Level::Fail);
    Ok(ExitCode::from(u8::from(failed)))
}

fn print_status(status: &Status, format: Format) -> Result<()> {
    if format == Format::Json {
        println!("{}", serde_json::to_string_pretty(status)?);
        return Ok(());
    }
    let none = || "none".to_string();
    println!("workspace   {}", status.workspace.display());
    println!(
        "container   {}",
        status.container.clone().unwrap_or_else(none)
    );
    println!("state       {}", status.state);
    if let Some(condition) = status.condition {
        let condition = serde_json::to_value(condition)?;
        println!("condition   {}", condition.as_str().unwrap_or_default());
    }
    let digest = status.image_digest.as_deref().unwrap_or("");
    println!("image       {} {digest}", status.image);
    println!(
        "home        {}",
        status.home_volume.clone().unwrap_or_else(none)
    );
    println!(
        "sessions    {}",
        if status.active_sessions {
            "active"
        } else {
            "none"
        }
    );
    println!(
        "policy      {}",
        describe(&status.profile, &status.settings)
    );
    if let Some(operation) = &status.last_operation {
        let age = state::unix_now().saturating_sub(operation.unix_time);
        let outcome = operation.error.as_deref().unwrap_or("ok");
        println!("last        {}, {age}s ago: {outcome}", operation.name);
    }
    Ok(())
}
