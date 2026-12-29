# Plan: cwrap Apple Container Agent Runner

Build `cwrap` as a small, standalone CLI that runs coding agents inside persistent Apple `container` VMs, with one regular container per repository. The harness will provide workspace lifecycle, trusted host-owned policy, agent images, explicit network and credential profiles, and recoverable reset/rebuild behavior. It will use Apple `container` for VM, image, filesystem, network, and process primitives instead of duplicating those mechanisms.

The first release targets Apple Silicon Macs running supported macOS and Apple `container` 1.8.0 or newer. It will ship a combined default agent image and support explicitly registered project images. It will not attempt to implement wrap's hostname allowlist proxy, scoped runtime credentials, desktop viewer, or Kubernetes workflow in v1.

## Assumptions and open decisions

- `cwrap` is a new Rust 2024 CLI in the sibling `../cwrap` project.
- Host policy and project registration live under `~/.config/cwrap/`. A repository-controlled policy file is never loaded automatically.
- A workspace is identified by the canonical repository path and maps to one persistent regular Apple container.
- The default profile is offline. Network access is opt-in through a named agent profile or an explicit network option.
- Agent state lives in a named guest volume. The repository is the only default host bind mount and is mounted read-write because agents edit it.
- The combined image initially includes the supported agents used by the local workflow. Package sources and versions must be pinned during implementation.
- Authentication is explicit. SSH forwarding and selected environment variables are opt-in. Whole-home, `.ssh`, and broad agent-config mounts are never defaults.
- The implementation should preserve an extension point for a future host proxy that adds hostname allowlists and scoped headers.

## Validation Commands

- `cargo fmt --check`
- `cargo test --all-targets`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo run -- --help`
- `cargo run -- doctor --format json`
- `CWRAP_E2E=1 cargo test --test apple_container -- --nocapture`

### Task 1: Bootstrap the CLI and trusted project registry

Create the standalone Rust package and the host-owned configuration model. Establish deterministic workspace IDs from canonical paths, safe config-file permissions, and explicit project image registration. Keep the command surface stable while leaving Apple-specific subprocess work behind an adapter.

- [x] Create the Cargo package with the CLI entry point, error type, logging, and command modules.
- [x] Implement `run`, `shell`, `exec`, `status`, `stop`, `reset`, `rebuild`, `purge`, `doctor`, `project register`, and `project show` parsing.
- [x] Store global and per-project policy under `~/.config/cwrap/` with restrictive permissions.
- [x] Canonicalize paths and derive deterministic, collision-resistant workspace IDs and container names.
- [x] Reject repository-controlled policy files and require explicit registration for project images.
- [x] Add unit tests for path aliases, ID stability, config round-trips, malformed config, and registration lookup.

### Task 2: Implement the Apple `container` command adapter and preflight checks

Wrap all external CLI calls in one typed adapter. Use argument arrays instead of shell interpolation, preserve exit status and stderr, and expose structured operations for system status, image inspection, container inspection, lifecycle calls, and interactive execution. Make failures actionable without deleting state automatically.

- [x] Implement subprocess execution with captured and inherited stream modes for interactive commands.
- [x] Add JSON parsing for `container inspect`, `container image inspect`, and status output.
- [x] Implement `doctor` checks for the executable, Apple Silicon, supported macOS, service state, and required `container` features.
- [x] Ensure normal commands start the Apple service automatically when it is stopped, and return the service error with a repair instruction if startup fails.
- [x] Add a fake-command adapter for deterministic unit tests of exit codes, malformed output, timeouts, and signal forwarding.
- [x] Add a real smoke check using `container system version` when the runtime is available.

### Task 3: Build the combined default image and explicit project image workflow

Provide a versioned combined image with the shell, Git, certificates, common diagnostics, and supported coding agents. Keep image construction separate from workspace policy. Project-specific images are allowed only after explicit host-side registration and must be identified by a recorded tag or digest.

- [x] Add a pinned Containerfile for the combined ARM64 agent image.
- [x] Create the guest user, home directory, working directory, and keeper command needed by persistent containers.
- [x] Pin agent package versions and make the build fail clearly when an agent cannot be installed.
- [x] Implement `image build` through `container build` with resource options and digest capture.
- [x] Implement explicit project registration for an image reference or registered Containerfile path.
- [x] Record image identity in host policy and container labels.
- [x] Test image metadata parsing and ensure an image change never silently replaces an existing workspace container.

### Task 4: Implement persistent workspace lifecycle and locking

Create one regular Apple container per registered workspace, with a long-lived keeper process and a named agent-state volume. Mount only the canonical repository at `/workspace`, apply host-owned resource and runtime settings, and reuse the container across shell and agent invocations.

- [x] Implement per-workspace locking for create, start, stop, reset, rebuild, and purge operations.
- [x] Create and reuse named state volumes without mounting the host home directory.
- [x] Create containers with the registered image, keeper process, repository mount, guest home volume, labels, CPU, memory, UID/GID, and capability policy.
- [x] Implement `start`, `stop`, `reset`, `rebuild`, and `purge` with explicit preservation or deletion semantics.
- [x] Preserve an existing container when rebuild or image creation fails.
- [x] Detect missing, stopped, stale, and metadata-mismatched containers without silently deleting them.
- [x] Add integration coverage for first creation, reuse, stop/start persistence, reset, rebuild, concurrent calls, and failed operations.

### Task 5: Add explicit network, credential, and mount profiles

Make host exposure an intentional policy choice. The offline profile will use `--network none`, avoid SSH and inherited environment variables, and retain only the repository and guest-state mounts. The agent profile will opt into the standard network and selected credentials. A host-only profile can support future proxy work without granting direct external access.

- [x] Define profile schemas for `offline`, `agent`, and `host-only` behavior.
- [x] Make offline the default and require an explicit profile or network option for external access.
- [x] Implement environment allowlists with no automatic host-environment inheritance.
- [x] Implement opt-in SSH-agent forwarding using Apple `container --ssh`.
- [x] Add capability and path-hardening settings, starting from the regular-container defaults and testing a stricter capability drop.
- [x] Support read-only configuration mounts only through explicit trusted host policy.
- [x] Print the effective profile, image, mounts, network, and credential choices with values redacted.
- [x] Add security tests confirming that unlisted environment variables, home directories, SSH key files, and repository policy files stay out of the guest.

### Task 6: Implement interactive agent execution and shell integration

Run agents inside the persistent container through `container exec -it`, preserving terminal behavior, exit status, signals, and the guest state volume. Support both an explicit agent command and a wrap-like `--` command form while keeping the lifecycle commands available for diagnosis and recovery.

- [x] Implement `run <agent>`, `shell`, and `exec -- <command>` with inherited interactive streams.
- [x] Add agent command validation and clear errors when the selected image does not contain the requested agent.
- [x] Preserve command exit status and forward interrupts and termination signals correctly.
- [x] Implement `status` with container state, image identity, profile, mount summary, and last operation information.
- [x] Support the shorthand `cwrap -- <command>` without weakening profile or policy checks.
- [x] Add tests for interactive/non-interactive dispatch, argument preservation, exit status, signal handling, and redacted status output.

### Task 7: Verify the real macOS workflow and document operations

Exercise the runtime on an Apple Silicon Mac instead of relying only on mocked subprocesses. Document installation, image registration, profiles, authentication choices, lifecycle commands, security boundaries, and the features deliberately deferred from v1.

- [x] Add the `apple_container` end-to-end test target gated by `CWRAP_E2E=1`.
- [x] Verify `doctor`, image build, container creation, agent launch, shell access, repository writes, offline networking, explicit network access, SSH forwarding, stop/start, reset, rebuild, and purge.
- [x] Verify that a failed image build and a failed guest command preserve recoverable state.
- [x] Document the warning that read-write repository mounts intentionally allow guest writes to the host project.
- [x] Document that `container machine` is unsupported for untrusted agents in this workflow.
- [x] Add installation and completion instructions without modifying the existing dotfiles agent wrappers automatically.
- [x] Run all validation commands and record the actual Apple Silicon/macOS/container versions used.

## Implementation record (2026-12-29)

Validated on Apple Silicon, macOS 27.0 (26A428), Apple `container` 1.8.0 (762220b), Rust 1.91.1. The runtime was unpacked beside the installed 1.0.0 and used a separate application root.

Decisions made during the review:

- `container` 1.8.0 is a hard minimum because discovery uses `list --label`.
- Sessions replace the cwrap process with `container exec`, so there is no signal or terminal relay. A shared file lock inherited by that process marks the session as active.
- Network, SSH, mounts and capabilities are fixed when a container is created. A mismatch is refused until `rebuild`; an image change is only reported.
- Replacements get a new name and must start before the old container is deleted. Two containers never run on one home volume.
- All capabilities are dropped by default. The stricter set worked for every bundled agent, so Apple's defaults became the opt-in.
- The guest UID is fixed at 1000 because virtiofs maps any guest UID to the macOS user.
- A forwarded SSH socket is owned by root in the guest, so cwrap makes it accessible after every start.
- The default image contains claude, codex and pi. `agy` is not included.
- A missing kernel is reported, not installed, because it is a download of about 680 MB.
- `start`, `image build` and `completions` were added to the command list.

Not verified: logging in to an agent or running a model request, and forwarding the real 1Password SSH agent. The SSH check used a throwaway agent.
