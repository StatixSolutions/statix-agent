use std::{collections::HashMap, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use crate::{
    config::agent_state_dir,
    jobs::runners::container::lxc::{
        configure_runtime, network_command, runtime_command, runtime_guest_dns_command,
        runtime_guest_network_command, runtime_ipv4,
    },
};

use super::protocol::{
    ConsoleTarget, ContainerHealth, ContainerState, NetworkSpec, PortProtocol, RuntimeSpec,
    ServiceSpec, ServiceStatus, WorkloadSpec,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(60 * 15);

pub struct RuntimeObservation {
    pub ready: bool,
    pub address: Option<String>,
}

pub struct WorkloadObservation {
    pub services: Vec<ServiceStatus>,
    pub ready: bool,
}

pub async fn reconcile_runtime(runtime: &RuntimeSpec) -> Result<RuntimeObservation> {
    if !matches!(runtime.spec.runtime_type, super::protocol::RuntimeType::Lxc) {
        bail!("runtime type is not supported by this agent build");
    }
    let (distribution, release) = validate_runtime_spec(runtime)?;
    let name = runtime_name(&runtime.meta.id);
    let existing_state = lxc_state(&name).await?;

    if existing_state.is_none() {
        if matches!(runtime.spec.power, super::protocol::PowerState::Stopped) {
            return Ok(RuntimeObservation {
                ready: true,
                address: None,
            });
        }
        ensure_lxc_network().await?;
        let cpu = runtime.spec.resources.cpu.ceil().clamp(1.0, u8::MAX as f64) as u32;
        let memory = runtime.spec.resources.memory_mb.min(u32::MAX as u64) as u32;
        let args = vec![
            "-t".to_owned(),
            "download".to_owned(),
            "--".to_owned(),
            "-d".to_owned(),
            distribution,
            "-r".to_owned(),
            release,
            "-a".to_owned(),
            lxc_arch().to_owned(),
        ];
        let output = run(runtime_command("lxc-create", &name, &args)).await?;
        ensure_success(&output, "create LXC runtime")?;
        configure_runtime(&name, cpu, memory)?;
    }

    let state = lxc_state(&name).await?.unwrap_or_default();
    if matches!(runtime.spec.power, super::protocol::PowerState::Stopped) {
        if state == "RUNNING" {
            ensure_success(
                &run(runtime_command("lxc-stop", &name, &["--kill".to_owned()])).await?,
                "stop LXC runtime",
            )?;
        }
        return Ok(RuntimeObservation {
            ready: true,
            address: None,
        });
    }

    if state != "RUNNING" {
        ensure_success(
            &run(runtime_command("lxc-start", &name, &["-d".to_owned()])).await?,
            "start LXC runtime",
        )?;
        ensure_success(
            &run(runtime_command(
                "lxc-wait",
                &name,
                &[
                    "-s".to_owned(),
                    "RUNNING".to_owned(),
                    "-t".to_owned(),
                    "30".to_owned(),
                ],
            ))
            .await?,
            "wait for LXC runtime",
        )?;
        if let Some(command) = runtime_guest_network_command(&name) {
            let _ = run(command).await?;
        }
        let _ = run(runtime_guest_dns_command(&name)).await?;
    }

    ensure_docker(&name).await?;

    let address = runtime_ipv4(&name).await?.to_string();
    ensure_runtime_console(&runtime.meta.id, &name, &address).await?;
    Ok(RuntimeObservation {
        ready: true,
        address: Some(address),
    })
}

/// Return the agent-managed SSH target for a running LXC runtime.
pub async fn console_target(runtime_id: &str) -> Result<Option<ConsoleTarget>> {
    validate_id(runtime_id)?;
    let directory = console_state_dir(runtime_id)?;
    let identity_file = directory.join("id_ed25519");
    let known_hosts_file = directory.join("known_hosts");
    if !tokio::fs::try_exists(&identity_file).await?
        || !tokio::fs::try_exists(&known_hosts_file).await?
    {
        return Ok(None);
    }
    let address = runtime_ipv4(&runtime_name(runtime_id)).await?.to_string();
    Ok(Some(ConsoleTarget {
        host: address,
        port: 22,
        user: "statix".into(),
        identity_file: identity_file.to_string_lossy().into_owned(),
        known_hosts_file: Some(known_hosts_file.to_string_lossy().into_owned()),
    }))
}

fn console_state_dir(runtime_id: &str) -> Result<std::path::PathBuf> {
    validate_id(runtime_id)?;
    Ok(agent_state_dir()?.join("consoles").join(runtime_id))
}

async fn ensure_runtime_console(runtime_id: &str, name: &str, address: &str) -> Result<()> {
    let directory = console_state_dir(runtime_id)?;
    tokio::fs::create_dir_all(&directory).await?;
    tokio::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).await?;

    let identity_file = directory.join("id_ed25519");
    let public_key_file = directory.join("id_ed25519.pub");
    if !tokio::fs::try_exists(&identity_file).await? {
        let output = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&identity_file)
            .output()
            .await
            .context("start ssh-keygen for runtime console")?;
        if !output.status.success() {
            bail!(
                "ssh-keygen failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    tokio::fs::set_permissions(&identity_file, std::fs::Permissions::from_mode(0o600)).await?;
    let public_key = tokio::fs::read_to_string(&public_key_file).await?;
    let guest_script = format!(
        "set -eu; \
         export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; \
         if ! command -v useradd >/dev/null; then apt-get update; DEBIAN_FRONTEND=noninteractive apt-get install -y passwd; fi; \
         if ! id statix >/dev/null 2>&1; then useradd --create-home --shell /bin/bash statix; fi; \
         if ! command -v sshd >/dev/null 2>&1; then apt-get update; DEBIAN_FRONTEND=noninteractive apt-get install -y openssh-server; fi; \
         install -d -o statix -g statix -m 0700 /home/statix/.ssh; \
         printf '%s\\n' {} > /home/statix/.ssh/authorized_keys; \
         chown statix:statix /home/statix/.ssh/authorized_keys; chmod 0600 /home/statix/.ssh/authorized_keys; \
         install -d -m 0755 /etc/ssh/sshd_config.d; \
         printf '%s\\n' 'PubkeyAuthentication yes' 'PasswordAuthentication no' 'PermitRootLogin no' 'AllowUsers statix' > /etc/ssh/sshd_config.d/90-statix-console.conf; \
         systemctl enable ssh; systemctl restart ssh",
        shell_quote(public_key.trim()),
    );
    let output = run(runtime_command(
        "lxc-attach",
        name,
        &["--".into(), "bash".into(), "-lc".into(), guest_script],
    ))
    .await?;
    ensure_success(&output, "provision runtime SSH console")?;

    let host_key = run(runtime_command(
        "lxc-attach",
        name,
        &[
            "--".into(),
            "cat".into(),
            "/etc/ssh/ssh_host_ed25519_key.pub".into(),
        ],
    ))
    .await?;
    ensure_success(&host_key, "read runtime SSH host key")?;
    let host_key = String::from_utf8_lossy(&host_key.stdout);
    let known_hosts = directory.join("known_hosts");
    tokio::fs::write(&known_hosts, format!("{address} {}\n", host_key.trim())).await?;
    tokio::fs::set_permissions(&known_hosts, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(())
}

pub async fn reconcile_workload(workload: &WorkloadSpec) -> Result<WorkloadObservation> {
    validate_id(&workload.spec.runtime_id)?;
    validate_id(&workload.meta.id)?;
    let name = runtime_name(&workload.spec.runtime_id);
    if lxc_state(&name).await?.as_deref() != Some("RUNNING") {
        bail!("runtime {} is not running", workload.spec.runtime_id);
    }
    let state_dir = agent_state_dir()?;
    let project_dir = state_dir
        .join("projects")
        .join(&workload.meta.project_id)
        .join(&workload.meta.id);
    tokio::fs::create_dir_all(&project_dir).await?;
    let compose_path = project_dir.join("compose.json");
    let compose = compose_document(workload)?;
    tokio::fs::write(&compose_path, serde_json::to_vec_pretty(&compose)?).await?;
    let guest_path = format!("/home/statix/docker/{}.json", workload.meta.id);
    let copy_cmd = format!("cat > {}", shell_quote(&guest_path));
    let mut command = command(runtime_command(
        "lxc-attach",
        &name,
        &["--".into(), "bash".into(), "-lc".into(), copy_cmd],
    ));
    command.stdin(Stdio::piped());
    let mut child = command.spawn().context("start compose file transfer")?;
    let bytes = tokio::fs::read(&compose_path).await?;
    child
        .stdin
        .take()
        .context("open LXC stdin")?
        .write_all(&bytes)
        .await?;
    let output = timeout(COMMAND_TIMEOUT, child.wait_with_output()).await??;
    ensure_success(&output, "copy workload definition to runtime")?;

    let project = compose_project_name(&workload.meta.project_id, &workload.meta.id);
    let run_line = format!(
        "su -s /bin/bash - statix -c {}",
        shell_quote(&format!(
            "docker compose --project-name {} --file {} up --detach --remove-orphans",
            shell_quote(&project),
            shell_quote(&guest_path)
        )),
    );
    let output = run(runtime_command(
        "lxc-attach",
        &name,
        &["--".into(), "bash".into(), "-lc".into(), run_line],
    ))
    .await?;
    ensure_success(&output, "apply Docker workload")?;

    let inspect_line = format!(
        "su -s /bin/bash - statix -c {}",
        shell_quote(&format!(
            "docker compose --project-name {} --file {} ps --all --format json",
            shell_quote(&project),
            shell_quote(&guest_path)
        )),
    );
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(u64::from(workload.spec.rollout.health_timeout_sec));
    loop {
        let output = run(runtime_command(
            "lxc-attach",
            &name,
            &[
                "--".into(),
                "bash".into(),
                "-lc".into(),
                inspect_line.clone(),
            ],
        ))
        .await?;
        ensure_success(&output, "inspect Docker workload")?;
        let services = parse_compose_status(
            &String::from_utf8_lossy(&output.stdout),
            &workload.spec.services,
        );
        let ready = services.len() == workload.spec.services.len()
            && services.iter().all(|service| {
                matches!(service.state, ContainerState::Running)
                    && !matches!(
                        service.health,
                        ContainerHealth::Unhealthy | ContainerHealth::Starting
                    )
            });
        let terminal_failure = services
            .iter()
            .any(|service| matches!(service.state, ContainerState::Exited | ContainerState::Dead));
        if ready || terminal_failure || tokio::time::Instant::now() >= deadline {
            return Ok(WorkloadObservation { services, ready });
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn remove_runtime(runtime_id: &str) -> Result<()> {
    validate_id(runtime_id)?;
    let name = runtime_name(runtime_id);
    if lxc_state(&name).await?.is_some() {
        let output = run(runtime_command("lxc-destroy", &name, &["-f".to_owned()])).await?;
        ensure_success(&output, "destroy LXC runtime")?;
    }
    let console_state = console_state_dir(runtime_id)?;
    match tokio::fs::remove_dir_all(console_state).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub async fn remove_workload(workload: &WorkloadSpec) -> Result<()> {
    validate_id(&workload.spec.runtime_id)?;
    validate_id(&workload.meta.id)?;
    let name = runtime_name(&workload.spec.runtime_id);
    if lxc_state(&name).await?.as_deref() != Some("RUNNING") {
        return Ok(());
    }
    let path = format!("/home/statix/docker/{}.json", workload.meta.id);
    let project = compose_project_name(&workload.meta.project_id, &workload.meta.id);
    let line = format!(
        "su -s /bin/bash - statix -c {}",
        shell_quote(&format!(
            "docker compose --project-name {} --file {} down --remove-orphans",
            shell_quote(&project),
            shell_quote(&path)
        )),
    );
    let output = run(runtime_command(
        "lxc-attach",
        &name,
        &["--".into(), "bash".into(), "-lc".into(), line],
    ))
    .await?;
    ensure_success(&output, "remove Docker workload")?;
    let state_dir = agent_state_dir()?;
    let project_dir = state_dir
        .join("projects")
        .join(&workload.meta.project_id)
        .join(&workload.meta.id);
    let _ = tokio::fs::remove_dir_all(project_dir).await;
    Ok(())
}

async fn ensure_lxc_network() -> Result<()> {
    let output = run(network_command()).await?;
    ensure_success(&output, "prepare LXC bridge")
}

async fn provision_docker(name: &str) -> Result<()> {
    let script = concat!(
        "set -eu; ",
        "export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; ",
        "command -v apt-get >/dev/null || { echo 'Docker workloads currently require an apt-based runtime' >&2; exit 1; }; ",
        "apt-get update; ",
        "if ! command -v useradd >/dev/null || ! command -v usermod >/dev/null; then DEBIAN_FRONTEND=noninteractive apt-get install -y passwd; fi; ",
        "if ! id statix >/dev/null 2>&1; then useradd --create-home --shell /bin/bash statix; fi; ",
        "install -d -o statix -g statix -m 0755 /home/statix/docker; ",
        "DEBIAN_FRONTEND=noninteractive apt-get install -y docker.io docker-compose-v2; ",
        "install -d /etc/docker; printf '%s\\n' '{\"storage-driver\":\"vfs\"}' > /etc/docker/daemon.json; ",
        "systemctl enable --now docker; systemctl restart docker; usermod --append --groups docker statix; docker info >/dev/null"
    );
    let output = run(runtime_command(
        "lxc-attach",
        name,
        &["--".into(), "bash".into(), "-lc".into(), script.into()],
    ))
    .await?;
    ensure_success(&output, "install Docker in LXC runtime")
}

async fn ensure_docker(name: &str) -> Result<()> {
    let check = run(runtime_command(
        "lxc-attach",
        name,
        &[
            "--".into(),
            "bash".into(),
            "-lc".into(),
            "command -v docker >/dev/null && systemctl is-active --quiet docker".into(),
        ],
    ))
    .await?;
    if check.status.success() {
        return Ok(());
    }
    provision_docker(name).await
}

pub(super) async fn lxc_state(name: &str) -> Result<Option<String>> {
    let output = run(runtime_command("lxc-info", name, &["-sH".to_owned()])).await?;
    if !output.status.success() {
        let detail = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if is_missing_container_error(&detail) {
            return Ok(None);
        }
        ensure_success(&output, "inspect LXC runtime")?;
    }
    let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!state.is_empty()).then_some(state))
}

fn is_missing_container_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    (message.contains("lxc-info") && message.contains("not found"))
        || (message.contains("container")
            && (message.contains("does not exist")
                || message.contains("doesn't exist")
                || message.contains("no such")
                || message.contains("not found")))
        || (message.contains("statix-") && message.contains("doesn't exist"))
}

async fn run(args: Vec<String>) -> Result<std::process::Output> {
    let (program, rest) = args.split_first().ok_or_else(|| anyhow!("empty command"))?;
    let mut command = command_from(program, rest);
    timeout(COMMAND_TIMEOUT, command.output())
        .await
        .context("runtime command timed out")?
        .context("runtime command failed to start")
}

fn command(args: Vec<String>) -> Command {
    let (program, rest) = args.split_first().expect("command vector is non-empty");
    command_from(program, rest)
}

fn command_from(program: &str, args: &[String]) -> Command {
    let mut command = Command::new(program);
    command.args(args).kill_on_drop(true);
    command
}

fn ensure_success(output: &std::process::Output, action: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    bail!(
        "{action} failed ({}): {}",
        output.status,
        [stdout, stderr]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

pub(super) fn parse_image(image: &str) -> Result<(String, String)> {
    let (distribution, release) = image.trim().split_once(':').ok_or_else(|| {
        anyhow!("runtime image must use distribution:release format, such as ubuntu:24.04")
    })?;
    if distribution.is_empty() || release.is_empty() || distribution.contains('/') {
        bail!("invalid LXC image reference: {image}");
    }
    let release = match (distribution, release) {
        ("ubuntu", "24.04") => "noble",
        ("ubuntu", "22.04") => "jammy",
        ("ubuntu", "20.04") => "focal",
        _ => release,
    };
    Ok((distribution.to_owned(), release.to_owned()))
}

pub(super) fn validate_runtime_spec(runtime: &RuntimeSpec) -> Result<(String, String)> {
    validate_id(&runtime.meta.id)?;
    parse_image(&runtime.spec.image)
}

fn lxc_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("invalid resource identifier");
    }
    Ok(())
}

fn runtime_name(id: &str) -> String {
    format!("statix-{id}")
}

fn compose_project_name(project_id: &str, workload_id: &str) -> String {
    format!("stx-{}-{}", sanitize(project_id), sanitize(workload_id))
}

fn sanitize(value: &str) -> String {
    value
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn protocol_name(protocol: PortProtocol) -> &'static str {
    match protocol {
        PortProtocol::Tcp => "tcp",
        PortProtocol::Udp => "udp",
    }
}

fn compose_document(workload: &WorkloadSpec) -> Result<Value> {
    let networks = workload
        .spec
        .networks
        .iter()
        .map(|(name, network)| (name.clone(), json!({ "internal": network.internal })))
        .collect::<serde_json::Map<_, _>>();
    let services = workload
        .spec
        .services
        .iter()
        .map(|service| {
            compose_service(service, &workload.spec.networks)
                .map(|value| (service.name.clone(), value))
        })
        .collect::<Result<serde_json::Map<_, _>>>()?;
    let _typecheck: &HashMap<String, NetworkSpec> = &workload.spec.networks;
    Ok(json!({ "services": services, "networks": networks }))
}

fn compose_service(
    service: &ServiceSpec,
    _networks: &HashMap<String, NetworkSpec>,
) -> Result<Value> {
    let mut result = serde_json::Map::new();
    result.insert("image".into(), json!(service.image));
    if let Some(command) = &service.command {
        result.insert("command".into(), json!(command));
    }
    if let Some(entrypoint) = &service.entrypoint {
        result.insert("entrypoint".into(), json!(entrypoint));
    }
    if !service.env.is_empty() {
        result.insert("environment".into(), json!(service.env));
    }
    result.insert(
        "restart".into(),
        json!(match service.restart {
            super::protocol::RestartPolicy::No => "no",
            super::protocol::RestartPolicy::OnFailure => "on-failure",
            super::protocol::RestartPolicy::Always => "always",
            super::protocol::RestartPolicy::UnlessStopped => "unless-stopped",
        }),
    );
    if !service.networks.is_empty() {
        result.insert("networks".into(), json!(service.networks));
    }
    if !service.depends_on.is_empty() {
        result.insert("depends_on".into(), json!(service.depends_on));
    }
    if !service.mounts.is_empty() {
        result.insert(
            "volumes".into(),
            json!(
                service
                    .mounts
                    .iter()
                    .map(|mount| {
                        format!(
                            "{}:{}{}",
                            mount.source,
                            mount.target,
                            if mount.read_only { ":ro" } else { "" }
                        )
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    let mut ports = service
        .ports
        .iter()
        .map(|port| format!("{}/{}", port.container, protocol_name(port.protocol)))
        .collect::<Vec<_>>();
    if let Some(expose) = &service.expose {
        if let (Some(host), Some(target)) = (expose.bridge_port, expose.target_port) {
            ports.push(format!(
                "{}:{}:{}/{}",
                expose.bridge_ip.as_deref().unwrap_or("0.0.0.0"),
                host,
                target,
                protocol_name(expose.protocol)
            ));
        }
    }
    if !ports.is_empty() {
        result.insert("ports".into(), json!(ports));
    }
    if let Some(health) = &service.healthcheck {
        let mut test = vec!["CMD".to_owned()];
        test.extend(health.command.clone());
        result.insert(
            "healthcheck".into(),
            json!({
                "test": test,
                "interval": format!("{}s", health.interval_sec),
                "timeout": format!("{}s", health.timeout_sec),
                "retries": health.retries,
                "start_period": format!("{}s", health.start_period_sec),
            }),
        );
    }
    if let Some(limits) = &service.limits {
        result.insert(
            "deploy".into(),
            json!({ "resources": { "limits": {
                "cpus": limits.cpu.map(|value| value.to_string()),
                "memory": limits.memory_mb.map(|value| format!("{value}M")),
            }}}),
        );
    }
    Ok(Value::Object(result))
}

fn parse_compose_status(output: &str, requested: &[ServiceSpec]) -> Vec<ServiceStatus> {
    let mut statuses = HashMap::new();
    let entries = match serde_json::from_str::<Value>(output) {
        Ok(Value::Array(entries)) => entries,
        _ => output
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect(),
    };
    for value in entries {
        let name = value
            .get("Service")
            .or_else(|| value.get("Name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let state_text = value
            .get("State")
            .and_then(Value::as_str)
            .unwrap_or("missing")
            .to_ascii_lowercase();
        let state = match state_text.as_str() {
            "running" => ContainerState::Running,
            "restarting" => ContainerState::Restarting,
            "created" => ContainerState::Created,
            "exited" => ContainerState::Exited,
            "dead" => ContainerState::Dead,
            _ => ContainerState::Missing,
        };
        let health_text = value
            .get("Health")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_ascii_lowercase();
        let health = match health_text.as_str() {
            "healthy" => ContainerHealth::Healthy,
            "unhealthy" => ContainerHealth::Unhealthy,
            "starting" => ContainerHealth::Starting,
            _ => ContainerHealth::None,
        };
        statuses.insert(
            name.clone(),
            ServiceStatus {
                name,
                container_id: value.get("ID").and_then(Value::as_str).map(str::to_owned),
                image_digest: None,
                state,
                health,
                restart_count: value
                    .get("RestartCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(u32::MAX as u64) as u32,
                exit_code: value
                    .get("ExitCode")
                    .and_then(Value::as_i64)
                    .and_then(|code| i32::try_from(code).ok()),
                oom_killed: false,
                started_at: value
                    .get("StartedAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        );
    }
    requested
        .iter()
        .map(|service| {
            statuses
                .remove(&service.name)
                .unwrap_or_else(|| ServiceStatus {
                    name: service.name.clone(),
                    container_id: None,
                    image_digest: None,
                    state: ContainerState::Missing,
                    health: ContainerHealth::None,
                    restart_count: 0,
                    exit_code: None,
                    oom_killed: false,
                    started_at: None,
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::protocol::{RestartPolicy, RuntimeType};

    fn service(name: &str) -> ServiceSpec {
        ServiceSpec {
            name: name.into(),
            image: "busybox:1.36".into(),
            command: None,
            entrypoint: None,
            env: HashMap::new(),
            secrets: Vec::new(),
            mounts: Vec::new(),
            ports: Vec::new(),
            expose: None,
            networks: Vec::new(),
            restart: RestartPolicy::UnlessStopped,
            healthcheck: None,
            limits: None,
            depends_on: Vec::new(),
        }
    }

    #[test]
    fn parses_compose_json_array_and_reports_missing_services() {
        let requested = vec![service("worker"), service("api")];
        let output = r#"[{"ID":"abc123","Service":"worker","State":"running","Health":"none"}]"#;

        let observed = parse_compose_status(output, &requested);

        assert!(matches!(observed[0].state, ContainerState::Running));
        assert_eq!(observed[0].container_id.as_deref(), Some("abc123"));
        assert!(matches!(observed[1].state, ContainerState::Missing));
    }

    #[test]
    fn only_treats_explicit_missing_container_errors_as_absent() {
        assert!(is_missing_container_error("lxc-info: statix-r1 not found"));
        assert!(is_missing_container_error("statix-r1 doesn't exist"));
        assert!(!is_missing_container_error("sudo: a password is required"));
        assert!(!is_missing_container_error(
            "sudo: helper command not found"
        ));
        assert!(!is_missing_container_error("LXC command failed"));
    }

    #[tokio::test]
    async fn rejects_microvm_before_invoking_host_tools() {
        let runtime = RuntimeSpec {
            api_version: "statix.node/v1".into(),
            kind: "Runtime".into(),
            meta: crate::transport::protocol::ObjectMeta {
                id: "r1".into(),
                project_id: "p1".into(),
                node_id: "n1".into(),
                generation: 1,
                labels: HashMap::new(),
            },
            spec: crate::transport::protocol::RuntimeSpecBody {
                runtime_type: RuntimeType::Microvm,
                image: "ubuntu:24.04".into(),
                resources: crate::transport::protocol::Resources {
                    cpu: 1.0,
                    memory_mb: 1024,
                    disk_gb: 10,
                    gpu: None,
                },
                power: crate::transport::protocol::PowerState::Running,
                console: None,
            },
        };

        let error = reconcile_runtime(&runtime).await.err().unwrap();
        assert!(error.to_string().contains("not supported"));
    }
}
