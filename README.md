# cwrap

Runs coding agents in persistent Apple `container` VMs, one per repository.
The host decides what each VM can see. By default that is the repository, a
private home volume, and no network.

```sh
cwrap image build                        # once: claude, codex and pi
cwrap run --profile agent claude         # with network access; remembered for this repo
cwrap -- git status                      # run any command
cwrap shell
```

## Install

Needs an Apple Silicon Mac, macOS 26 or newer, and
[Apple container](https://github.com/apple/container/releases) 1.8.0 or newer.

```sh
container system start                   # offers to install the Linux kernel
cargo install --path . --locked
cwrap doctor
cwrap completions fish > ~/.config/fish/completions/cwrap.fish   # or zsh, bash
```

cwrap starts the container service when it is stopped. It never installs a
kernel and never changes existing agent wrappers.

## Security boundary

- **The repository is writable.** The guest can change every file in it,
  including `.git/hooks`, `.git/config`, build scripts and editor tasks, which
  the host may later execute. Review changes before running anything on the host.
- Nothing else is shared by default: no home directory, SSH keys, agent
  configuration or host variables. The home directory, its parents and cwrap's
  own configuration cannot be used as a workspace or mount.
- Guest processes run as an unprivileged user without Linux capabilities, so
  `sudo` and `apt` do not work. Put extra tools in a project image.
- `agent` opens the whole NAT network: the internet, your LAN, services on the
  Mac, and other containers on that network. There is no hostname allowlist.
- SSH forwarding lets the guest use every key in the agent while it runs.
- An agent login is stored in the home volume. With network access, the agent
  can send out anything it can read.
- Policy files in a repository (`cwrap.toml`, `.cwrap.toml`, `.cwrap`) are
  ignored with a warning, because the guest could write them.
- Do not use `container machine` for untrusted agents. It mounts your home
  directory read-write, forwards SSH and grants all capabilities.

## Profiles

| Profile | Network | SSH | Variables |
| --- | --- | --- | --- |
| `offline` (default) | none | no | none |
| `agent` | NAT | no | none |
| `host-only` | host-only, no DNS | no | none |

`--profile`, `--network` and `--ssh` are fixed when the container is created.
Asking for other values later is refused until `cwrap rebuild` applies them; the
choice then stays with the workspace. `--env NAME` applies to one session and
takes the value from the host environment, so values are never stored or shown.

Define profiles in `~/.config/cwrap/config.toml`:

```toml
default_profile = "offline"
cpus = 4
memory = "4G"

[profiles.work]
network = "default"                      # none, default or host-only; required
ssh = true
env = ["ANTHROPIC_API_KEY"]
capabilities = "none"                    # or "default" for Apple's normal set
masked_paths = []
read_only_paths = []

[[profiles.work.mounts]]                 # always read-only
source = "/Users/me/shared-prompts"
target = "/opt/prompts"
```

Policy files must belong to you and not be writable by others.

## Authentication

Either log in inside the guest (`cwrap run claude`; the login stays in the home
volume), or forward a variable with `--env` or a profile. Host logins are not
copied.

## Projects and images

```sh
cwrap project register --profile agent --cpus 6 --memory 8G
cwrap project register --image ghcr.io/me/tools:3
cwrap project register --containerfile image/Containerfile && cwrap rebuild --build
cwrap project show
```

Registration records the image digest, or a hash of the Containerfile and every
file in its directory. A later change is refused until you register again. For a moved tag, run
`container image pull --platform linux/arm64 <image>` first. The build context
is the directory of the Containerfile: at most 64 MiB, without symlinks. Keep it
separate from the source tree, or every edit will need a new registration.

A project image needs `/bin/sh`, `sleep`, `chmod` and `chown`, and should define
a user with UID 1000 and home `/home/agent`; `ssh` fails without one. macOS maps
that UID to you on the repository mount.

## Lifecycle

| Command | Container | Agent home |
| --- | --- | --- |
| `start`, `stop` | kept | kept |
| `rebuild` | replaced | kept |
| `reset` | replaced | replaced |
| `purge` | deleted | deleted |

A replacement must start before the old container is deleted, so a failed build
or rebuild leaves you where you were. Commands that would end a running session
need `--force`. `cwrap status` shows the state and effective policy.

Moving a repository gives it a new identity. Remove the old one with
`cwrap -C /old/path purge`.

Guest exit statuses pass through. 127 means the command is not in the image, and
125 is a failure of cwrap itself.

## Limits

Linked Git worktrees and submodules keep their Git data outside the mount, so
`git` does not work in them. Paths containing `,` or `=` cannot be mounted.
Hostname allowlists, scoped credentials and a desktop viewer are not implemented.

## Development

`just check` runs lints and tests against a fake runtime. `just e2e` uses the
real one. `CWRAP_CONTAINER_BIN`, `CWRAP_CONFIG_DIR` and `CWRAP_STATE_DIR`
override the defaults. Agent versions are pinned in `image/package-lock.json`.
