mod dns;
mod network;
mod shell;
use crate::config::agent_state_dir;
use anyhow::{Context, Result, anyhow, bail};
use dns::{container_dns_config, guest_resolv_conf_command};
use network::{guest_ipv4_address, guest_network_command, lxc_bridge_network};
use std::{env, fs, io::Write, net::Ipv4Addr, path::PathBuf};
use tokio::process::Command as TokioCommand;
fn lxc_command(program: &str) -> TokioCommand {
    let mut command = TokioCommand::new("sudo");
    command
        .arg("-n")
        .arg("--preserve-env=STATIX_AGENT_STATE_DIR,STATE_DIRECTORY")
        .arg(lxc_helper_path())
        .arg(program);
    if let Ok(state_dir) = agent_state_dir() {
        command.env("STATIX_AGENT_STATE_DIR", state_dir);
    }
    if let Some(home) = lxc_process_home() {
        command.env("HOME", &home);
        command.env("XDG_CACHE_HOME", home.join(".cache"));
        command.env("XDG_CONFIG_HOME", home.join(".config"));
        command.env("XDG_DATA_HOME", home.join(".local").join("share"));
    }
    command.kill_on_drop(true);
    command
}

fn lxc_helper_path() -> String {
    std::env::var("STATIX_LXC_HELPER_PATH")
        .unwrap_or_else(|_| "/nix/var/nix/profiles/statix-agent/bin/statix-agent-lxc".to_owned())
}

fn lxc_process_home() -> Option<PathBuf> {
    env_path("STATIX_AGENT_STATE_DIR")
        .or_else(|| env_path("STATE_DIRECTORY"))
        .or_else(|| agent_state_dir().ok())
        .map(|path| path.join("lxc"))
}

fn lxc_storage_path() -> PathBuf {
    lxc_process_home()
        .map(|path| path.join("containers"))
        .unwrap_or_else(|| PathBuf::from("/var/lib/lxc"))
}

pub(crate) fn runtime_config_path(name: &str) -> PathBuf {
    lxc_storage_path().join(name).join("config")
}

pub(crate) fn runtime_command(program: &str, name: &str, args: &[String]) -> Vec<String> {
    let state_dir = agent_state_dir().unwrap_or_else(|_| PathBuf::from("/var/lib/statix-agent"));
    let mut command = vec![
        "env".to_string(),
        format!("STATIX_AGENT_STATE_DIR={}", state_dir.display()),
        "sudo".to_string(),
        "-n".to_string(),
        "--preserve-env=STATIX_AGENT_STATE_DIR,STATE_DIRECTORY".to_string(),
        lxc_helper_path().to_string(),
        program.to_string(),
        "-n".to_string(),
        name.to_string(),
        "-P".to_string(),
        lxc_storage_path().display().to_string(),
    ];
    command.extend(args.iter().cloned());
    command
}

pub(crate) fn network_command() -> Vec<String> {
    vec![
        "sudo".to_string(),
        "-n".to_string(),
        "--preserve-env=STATIX_LXC_NETWORK_BRIDGE,STATIX_LXC_NETWORK_GATEWAY".to_string(),
        lxc_helper_path().to_string(),
        "network-ensure".to_string(),
    ]
}

pub(crate) fn runtime_guest_network_command(name: &str) -> Option<Vec<String>> {
    let network = lxc_bridge_network()?;
    let guest_address = guest_ipv4_address(&network, name);
    Some(runtime_shell_command(
        name,
        guest_network_command(&network, guest_address),
    ))
}

pub(crate) fn runtime_guest_dns_command(name: &str) -> Vec<String> {
    runtime_shell_command(name, guest_resolv_conf_command(&container_dns_config()))
}

fn runtime_shell_command(name: &str, command: String) -> Vec<String> {
    runtime_command(
        "lxc-attach",
        name,
        &["--".into(), "bash".into(), "-lc".into(), command],
    )
}

pub(crate) async fn runtime_ipv4(name: &str) -> Result<Ipv4Addr> {
    let output = lxc_command("lxc-info")
        .arg("-n")
        .arg(name)
        .arg("-P")
        .arg(lxc_storage_path())
        .arg("-iH")
        .output()
        .await
        .with_context(|| format!("failed to inspect lxc runtime {name}"))?;
    if !output.status.success() {
        bail!(
            "failed to resolve IPv4 address for lxc runtime {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find_map(|value| value.parse().ok())
        .ok_or_else(|| anyhow!("lxc runtime {name} has no IPv4 address"))
}

pub(crate) fn configure_runtime(name: &str, cpu: u32, memory_mb: u32) -> Result<()> {
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(runtime_config_path(name))
        .with_context(|| format!("failed to open lxc config for {name}"))?;
    write_runtime_config(
        &mut config,
        cpu.min(u8::MAX as u32) as u8,
        memory_mb,
        enforce_lxc_limits(),
    )?;
    Ok(())
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn write_runtime_config(
    mut writer: impl Write,
    cpu: u8,
    memory_mb: u32,
    enforce_limits: bool,
) -> Result<()> {
    writeln!(writer, "\n# Statix runtime config")?;
    if enforce_limits {
        let memory_bytes = u64::from(memory_mb) * 1024 * 1024;
        let cpu_quota = u64::from(cpu) * 100_000;
        writeln!(writer, "lxc.cgroup2.memory.max = {memory_bytes}")?;
        writeln!(writer, "lxc.cgroup2.cpu.max = {cpu_quota} 100000")?;
    } else {
        writeln!(
            writer,
            "# cgroup limits requested by Statix are not written because enforcement was disabled."
        )?;
    }
    Ok(())
}

fn enforce_lxc_limits() -> bool {
    env::var("STATIX_LXC_ENFORCE_LIMITS")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}
