# statix-agent

Project layout:

This repo contains the Rust `statix-agent`, its Nix flake, an on-demand update
worker, and capability-aware host integration for systemd Linux systems.

## Releases and updates

Releases are immutable Nix flake revisions published to a signed binary cache.
Nodes install the exact revision into a Nix profile when commanded by the
orchestration plane; they never poll, run a timer, consume a mutable `latest`
URL, or execute a release-provided dependency script.

The installed target is `statix-agent-runtime`, a Nix closure containing the
agent and its host tools: LXC, networking, nginx, SSH,
WireGuard, and supporting utilities.

Install a systemd Linux host with:

```bash
curl -fsSL https://raw.githubusercontent.com/StatixSolutions/statix-agent/main/installers/install.sh \
  | sudo STATIX_FLAKE_URL=github:StatixSolutions/statix-agent bash
```

The installer installs the Nix daemon, creates the agent profile, exposes the
agent as `/usr/local/bin/statix-agent`, and installs an on-demand update
service. An orchestration `update_agent` operation supplies
an exact release revision. The agent realizes a new generation before
activation, restarts only the agent control plane, checks health and
capabilities, and rolls back the profile on failure.

The installed CLI uses the same service configuration and state locations as
the systemd agent by default: `/etc/statix/agent.json` and
`/var/lib/statix-agent`. It also provides service controls:

```sh
sudo statix-agent start
sudo statix-agent status
sudo statix-agent restart
sudo statix-agent logs --follow
sudo statix-agent stop
```

`statix-agent run` remains available for foreground diagnostics. Custom
deployments can override the default paths with `STATIX_AGENT_CONFIG` and
`STATIX_AGENT_STATE_DIR`.

Inspect or operate updates with:

```bash
sudo systemctl start statix-agent-update.service
```

The old per-distribution installers, updater, dependency installer, and
migration bundle have been removed. The Nix bootstrap is the only installation
path.

NixOS hosts should manage `services.statix-agent.package` through their normal
system flake and `nixos-rebuild`; the on-demand update service is for hosts
installed through the standalone bootstrap.

Agent upgrades are control-plane updates. The service uses
`KillMode=process` so long-lived deployed LXC runtimes are not stopped when the agent is restarted. Runtime state is
kept under the agent state directory so a new agent instance can reconnect to
existing runtimes. Release validation must prove that deployed application
traffic remains healthy throughout an update.

## Local build

```bash
cargo build --release
```

For local Nix evaluation and packaging, use:

```bash
nix flake check
nix build .#statix-agent
nix build .#statix-agent-capabilities
```

## Pull request checks

The `Test` GitHub Actions workflow runs on pull requests targeting `main` and
can also be started manually. Independent `Unit tests` and `Runner integration
tests` jobs run on Ubuntu 24.04, with 15- and 45-minute timeouts respectively.
New commits cancel superseded runs for the same PR.

Run the same checks locally with `just test` (`cargo test --locked --all-targets`),
`sudo just test-updater`, and `just test-runners`. CI uses stable Rust and the
committed Cargo lockfile.
## LXC integration test

Run `just test-runners` to exercise LXC lifecycle reconciliation and the
unprivileged console inside a disposable privileged Docker container.
Use `just test-runners-host` on an isolated host configured with the LXC helper.

Desired snapshots contain `nodeId`, `generation` and `runtimes`. Omit
`workloads` entirely. The agent rejects snapshots containing this field.
LXC images such as `ubuntu:24.04` must provide Bash and useradd for the
statix console account. The agent installs no guest packages.

## Logging

The agent writes human-readable structured logs to stderr, which systemd
captures in the journal. Logging defaults to `info` and can be filtered at
runtime with `RUST_LOG`, for example:

```sh
RUST_LOG=debug statix-agent run
journalctl -u statix-agent --no-pager -n 100
```

To manually update a standalone-bootstrap host to the latest published GitHub
release, use:

```sh
statix-agent update
```

The command resolves the latest release to its immutable commit, starts
`statix-agent-update.service`, waits for the oneshot to finish, and follows its
journal output. It requires access to GitHub release metadata and the Nix
binary cache. Orchestration-issued updates continue to use the exact revision
provided by the `update_agent` operation.

### Recover from a profile priority conflict on older installations

The update service runs the worker in the installed profile. Workers before
v0.18.2 can fail to install their own fix when Nix reports conflicting files
and suggests priorities 4 and 6. On a standalone host with the default paths,
run the v0.18.4 worker once while the update service is idle and no operations
are queued. It uses the normal health check, rollback and profile cleanup.

```bash
sudo /nix/var/nix/profiles/default/bin/nix --extra-experimental-features 'nix-command flakes' \
  shell 'github:StatixSolutions/statix-agent/ef8f96dc7755d3e74b5a50ad25fa6a2e8ee1a9f0#statix-agent-runtime' \
  --command env STATIX_AGENT_STATE_DIR=/var/lib/statix-agent \
  STATIX_AGENT_PROFILE=/nix/var/nix/profiles/statix-agent statix-agent update-worker
```

The revision pins the recovery worker. With an empty queue it installs the
latest GitHub release. Look for `agent update succeeded`, then use
`statix-agent update` for subsequent updates.

Agent and runtime output is retained by the agent in `$STATIX_AGENT_STATE_DIR/logs` as
structured JSONL, including while the agent reconnects. Statix reads bounded
pages from that spool through the authenticated agent connection; it does not
archive new log lines in the control-plane database. Files rotate at 100 MiB
and are kept for seven days. Runtime events include their
resource ID so the infrastructure view can request the relevant retained
output.

## LXC consoles

Legacy explicit SSH console targets are no longer supported. Remove the runtime's
console target from desired state to use the local LXC PTY console, and verify
the new console works before retiring any independently managed SSH access.

LXC consoles use a host PTY and the installed privileged LXC helper to attach
as the unprivileged `statix` user. They require a running LXC container, the
helper and its configured sudo access; guest SSH, SSH keys and guest network
connectivity are not required. The console uses the existing agent transport.

Upgrades leave existing guest SSH packages, configuration and authorized keys
in place. If those were created by an older agent and are no longer needed,
review any independently managed SSH access before manually removing the
`90-statix-console.conf` configuration, the relevant authorized key, and any
unneeded SSH packages. Legacy agent console credentials are removed when the
runtime is destroyed.
