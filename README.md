# cwrap

Run Claude Code, Codex and pi in their own Linux VM on your Mac, one persistent
VM per repository.

Coding agents are most useful when they can run commands without asking, and
that is a lot of trust to place in a process that can read your whole home
directory. cwrap gives the agent the repository and very little else, using
Apple's [`container`](https://github.com/apple/container) runtime.

```sh
cd ~/code/my-project
cwrap run --profile agent claude --dangerously-skip-permissions
```

- **One folder is shared.** The repository is mounted at `/workspace`. Your home
  directory, SSH keys, agent configuration and other projects are not there.
- **It remembers.** Logins, sessions and shell history live in a private volume
  for each repository and survive restarts and rebuilds.
- **Policy stays on the host.** Network, SSH, variables and mounts are chosen by
  you. Policy files inside a repository are ignored.
- **Offline by default.** Network access is something you ask for.

## Quick start

You need an Apple Silicon Mac with macOS 26 or newer and Apple `container` 1.8.0
or newer.

```sh
brew install melonamin/formulae/cwrap    # also installs Apple container
container system start                   # offers to install the Linux kernel
cwrap image build                        # once: claude, codex and pi
cwrap doctor                             # everything should say ok
```

Then, in any repository:

```sh
cwrap run --profile agent claude         # with network access
cwrap run codex                          # the profile is remembered
cwrap -- git status                      # run any command
cwrap shell                              # look around
```

The container starts on first use. cwrap starts the `container` service when it
is stopped, but never installs a kernel by itself.

Homebrew installs shell completions for fish, zsh and bash. Otherwise, generate
them:

```sh
cwrap completions fish > ~/.config/fish/completions/cwrap.fish
```

### Other ways to install

[mise](https://mise.jdx.dev) can install both cwrap and Apple `container`:

```sh
mise use -g container github:melonamin/cwrap
```

Leave out `container` if you already have it: all copies share one service. After
upgrading it with mise, run `container system stop` and `container system start`,
because the service runs from the folder of the version that started it.

mise hides releases less than 24 hours old. To install one right away, name the
version: `github:melonamin/cwrap@0.1.0`.

The remaining options need `container` from `brew install container` or
[its releases](https://github.com/apple/container/releases).

Download `cwrap-macos-arm64.tar.gz` from the
[latest release](https://github.com/melonamin/cwrap/releases/latest):

```sh
curl -fsSLO https://github.com/melonamin/cwrap/releases/latest/download/cwrap-macos-arm64.tar.gz
tar -xzf cwrap-macos-arm64.tar.gz cwrap
mv cwrap ~/.local/bin/                   # or any directory on your PATH
```

The binary is not notarized, so macOS may block a copy downloaded with a
browser. `curl` and mise are not affected.

Or build it with Rust 1.89 or newer:

```sh
cargo install --git https://github.com/melonamin/cwrap --locked
```

## What the agent can see

| In the VM | What it is | `rebuild` | `reset` |
| --- | --- | --- | --- |
| `/workspace` | Your repository, read-write | kept | kept |
| `/home/agent` | A private volume for this repository | kept | deleted |
| Everything else | The image | replaced | replaced |

Running cwrap in a subdirectory still mounts the whole repository and starts in
that subdirectory. Outside a Git repository, the current directory is mounted.
`cwrap status` shows the exact mounts and policy.

## Security boundary

cwrap limits what an agent can reach. It does not make its output safe to run.

- **The repository is writable.** The guest can change every file in it,
  including `.git/hooks`, `.git/config`, build scripts and editor tasks, which
  the host may later execute. Review changes before running anything on the host.
- **The repository is readable, including ignored files** such as `.env`. With
  network access, the agent can send out anything it can read. That includes
  agent logins and forwarded variables.
- `agent` opens the whole NAT network: the internet, your LAN, services on the
  Mac, and other containers on that network. There is no hostname allowlist.
- SSH forwarding lets the guest use every key in the agent while it runs.
- Guest processes run as an unprivileged user without Linux capabilities, so
  `sudo` and `apt` do not work. Put extra tools in a project image.
- The home directory, its parents, `~/.ssh` and cwrap's own policy and state
  directories cannot be used as a workspace or mount.
- Policy files in a repository (`cwrap.toml`, `.cwrap.toml`, `.cwrap`) are
  ignored with a warning, because the guest could write them.
- Do not use `container machine` for untrusted agents. It mounts your home
  directory read-write, forwards SSH and grants all capabilities.

## Authentication

Host logins are not copied. There are two ways to sign in:

- **Log in inside the VM.** Run `cwrap run --profile agent claude` and follow the
  prompts. The login stays in the home volume, so this is once per repository.
- **Forward variables from the host.** Nothing is stored in the VM, and values
  never appear in cwrap's output or argument lists.

```sh
cwrap run --env ANTHROPIC_API_KEY claude

# An API gateway works the same way
cwrap run --env ANTHROPIC_BASE_URL --env ANTHROPIC_AUTH_TOKEN claude
```

`--env` applies to one session. List the names in a profile to forward them
every time.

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

[[profiles.work.mounts]]                 # a directory; always read-only
source = "/Users/me/shared-prompts"
target = "/opt/prompts"
```

Policy files must belong to you and not be writable by others.

## Projects and images

```sh
cwrap project register --profile agent --cpus 6 --memory 8G
cwrap project register --image ghcr.io/me/tools:3
cwrap project register --containerfile image/Containerfile && cwrap rebuild --build
cwrap project show
```

Registration records the image digest, or a hash of the Containerfile and every
file in its directory. A later change is refused until you register again. For a
moved tag, run `container image pull --platform linux/arm64 <image>` first. The
build context is the directory of the Containerfile: at most 64 MiB, without
symlinks. Keep it separate from the source tree, or every edit will need a new
registration.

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

None of these touch the repository. A replacement must start before the old
container is deleted, so a failed build or rebuild leaves you where you were.
Commands that would end a running session need `--force`.

Moving a repository gives it a new identity. Remove the old one with
`cwrap -C /old/path purge`.

Guest exit statuses pass through. 127 means the command is not in the image, and
125 is a failure of cwrap itself.

## Limits

Linked Git worktrees and submodules keep their Git data outside the mount, so
`git` does not work in them. Paths containing `,` or `=` cannot be mounted.
Hostname allowlists, scoped credentials and a desktop viewer are not implemented.

## Development

```sh
just check                               # formatting, lints, tests on a fake runtime
just e2e                                 # tests on the real runtime
```

To release, set the version in `Cargo.toml` and push a matching `v*` tag.
Then update the version and checksum in the
[Homebrew formula](https://github.com/melonamin/homebrew-formulae/blob/main/Formula/cwrap.rb).

`CWRAP_CONTAINER_BIN`, `CWRAP_CONFIG_DIR` and `CWRAP_STATE_DIR` override the
defaults. Agent versions are pinned in `image/package-lock.json`.

## License

[MIT](LICENSE)
