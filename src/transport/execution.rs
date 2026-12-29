use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::{process::Command, time::timeout};

use crate::{
    config::agent_state_dir,
    lxc::{
        configure_runtime, network_command, runtime_command, runtime_guest_dns_command,
        runtime_guest_network_command, runtime_ipv4,
    },
};

use super::protocol::RuntimeSpec;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(60 * 15);

pub struct RuntimeObservation {
    pub ready: bool,
    pub address: Option<String>,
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

    ensure_runtime_user(&name).await?;
    let address = runtime_ipv4(&name).await.ok().map(|ip| ip.to_string());
    Ok(RuntimeObservation {
        ready: true,
        address,
    })
}

fn console_state_dir(runtime_id: &str) -> Result<std::path::PathBuf> {
    validate_id(runtime_id)?;
    Ok(agent_state_dir()?.join("consoles").join(runtime_id))
}

async fn ensure_runtime_user(name: &str) -> Result<()> {
    let script = "set -eu; export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; if ! id statix >/dev/null 2>&1; then useradd --create-home --shell /bin/bash statix; fi";
    let output = run(runtime_command(
        "lxc-attach",
        name,
        &["--".into(), "bash".into(), "-lc".into(), script.into()],
    ))
    .await?;
    ensure_success(&output, "provision runtime user")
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

async fn ensure_lxc_network() -> Result<()> {
    let output = run(network_command()).await?;
    ensure_success(&output, "prepare LXC bridge")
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

pub(super) fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("invalid resource identifier");
    }
    Ok(())
}

pub(super) fn runtime_name(id: &str) -> String {
    format!("statix-{id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::protocol::RuntimeType;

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
                labels: Default::default(),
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
