//! Command-line surface.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use crate::config::Network;
use crate::lifecycle::Overrides;

/// Run coding agents in persistent Apple container VMs, one per repository.
///
/// `cwrap -- <command>` is short for `cwrap exec -- <command>`.
#[derive(Debug, Parser)]
#[command(version, subcommand_negates_reqs = true, arg_required_else_help = true)]
pub struct Cli {
    /// Workspace directory [default: enclosing Git repository, or current directory]
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    pub workspace: Option<PathBuf>,

    /// Print each `container` command
    #[arg(short, long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub exec: ExecArgs,
}

impl Cli {
    /// Policy flags before a subcommand would otherwise be silently dropped.
    pub fn has_misplaced_flags(&self) -> bool {
        let session = &self.exec.session;
        let profile = &session.profile;
        self.command.is_some()
            && (profile.profile.is_some()
                || profile.network.is_some()
                || profile.ssh
                || !session.env.is_empty()
                || !self.exec.command.is_empty())
    }
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    /// Policy profile: offline, agent, host-only, or one from config.toml
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    /// Override the network of the profile
    #[arg(long, value_enum)]
    pub network: Option<Network>,

    /// Forward the host SSH agent
    #[arg(long)]
    pub ssh: bool,
}

impl From<ProfileArgs> for Overrides {
    fn from(args: ProfileArgs) -> Self {
        Self {
            profile: args.profile,
            network: args.network,
            ssh: args.ssh,
        }
    }
}

#[derive(Debug, Args)]
pub struct SessionArgs {
    #[command(flatten)]
    pub profile: ProfileArgs,

    /// Forward this host variable to the session (repeatable)
    #[arg(long, value_name = "NAME")]
    pub env: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[command(flatten)]
    pub session: SessionArgs,

    /// Command and arguments to run in the workspace
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ForceArgs {
    /// Proceed even if a session is active
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ConfirmArgs {
    #[command(flatten)]
    pub force: ForceArgs,

    /// Do not ask for confirmation
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// CPUs for the builder
    #[arg(long)]
    pub cpus: Option<u32>,

    /// Memory for the builder, such as 6G
    #[arg(long)]
    pub memory: Option<String>,

    /// Build without cached layers
    #[arg(long)]
    pub no_cache: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Text,
    Json,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run an agent, such as claude, codex or pi
    Run {
        #[command(flatten)]
        session: SessionArgs,
        /// Agent executable in the image, then its arguments unchanged
        // One list: with a separate agent field, clap would still claim
        // cwrap's own flags when they follow the agent name.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            required = true,
            value_names = ["AGENT", "ARGS"]
        )]
        command: Vec<String>,
    },
    /// Open a shell
    Shell {
        #[command(flatten)]
        session: SessionArgs,
    },
    /// Run a command
    Exec(ExecArgs),
    /// Create or start the workspace container without a session
    Start {
        #[command(flatten)]
        profile: ProfileArgs,
    },
    /// Stop the container; keeps everything
    Stop(ForceArgs),
    /// Replace the container; keeps the agent home volume
    Rebuild {
        #[command(flatten)]
        profile: ProfileArgs,
        #[command(flatten)]
        force: ForceArgs,
        /// Build the image first
        #[arg(long)]
        build: bool,
    },
    /// Replace the container and the agent home volume
    Reset {
        #[command(flatten)]
        profile: ProfileArgs,
        #[command(flatten)]
        confirm: ConfirmArgs,
    },
    /// Delete the container and the agent home volume
    Purge(ConfirmArgs),
    /// Show the container, image and effective policy
    Status {
        #[arg(long, value_enum, default_value = "text")]
        format: Format,
    },
    /// Check the host and the Apple container installation
    Doctor {
        #[arg(long, value_enum, default_value = "text")]
        format: Format,
    },
    /// Manage agent images
    #[command(subcommand)]
    Image(ImageCommand),
    /// Manage host-side project policy
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Print a shell completion script
    Completions { shell: Shell },
}

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    /// Build the default image, or the project's registered Containerfile
    Build(BuildArgs),
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Register or update this workspace; omitted settings are kept
    Register {
        /// Use this image; accepts its current digest
        #[arg(long, group = "source", value_name = "REFERENCE")]
        image: Option<String>,
        /// Build from this Containerfile; accepts its directory as it is now
        #[arg(long, group = "source", value_name = "PATH")]
        containerfile: Option<PathBuf>,
        /// Return to the default image
        #[arg(long, group = "source")]
        default_image: bool,
        /// Default profile for this project
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        #[arg(long)]
        cpus: Option<u32>,
        /// Container memory, such as 8G
        #[arg(long)]
        memory: Option<String>,
    },
    /// Show the registration
    Show,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from([&["cwrap"], args].concat())
    }

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn shorthand_accepts_policy_flags() {
        let cli = parse(&["--profile", "agent", "--", "git", "--version"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.exec.command, ["git", "--version"]);
        assert_eq!(cli.exec.session.profile.profile.as_deref(), Some("agent"));
    }

    #[test]
    fn agent_arguments_pass_through() {
        let cli = parse(&["run", "--ssh", "claude", "--profile", "x", "-p", "a b"]).unwrap();
        let Some(Command::Run { session, command }) = cli.command else {
            panic!("not run");
        };
        assert!(session.profile.ssh && session.profile.profile.is_none());
        assert_eq!(command, ["claude", "--profile", "x", "-p", "a b"]);
    }

    #[test]
    fn exec_needs_a_separator_and_a_command() {
        assert!(parse(&["exec", "ls"]).is_err());
        assert!(parse(&["exec"]).is_err());
        assert!(parse(&["exec", "--", "ls"]).is_ok());
        assert!(parse(&["bogus"]).is_err());
    }

    #[test]
    fn flags_before_a_subcommand_are_global_or_misplaced() {
        assert!(
            !parse(&["-C", "/x", "-v", "start"])
                .unwrap()
                .has_misplaced_flags()
        );
        for flag in [&["--profile", "agent"][..], &["--ssh"], &["--env", "A"]] {
            let cli = parse(&[flag, &["run", "claude"]].concat()).unwrap();
            assert!(cli.has_misplaced_flags(), "{flag:?}");
        }
        assert!(!parse(&["--ssh", "--", "ls"]).unwrap().has_misplaced_flags());
    }

    #[test]
    fn image_sources_are_exclusive() {
        assert!(parse(&["project", "register", "--image", "a", "--default-image"]).is_err());
    }
}
