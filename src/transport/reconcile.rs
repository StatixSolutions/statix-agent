//! Plans and applies desired-state snapshots, then reports observed status.

use super::protocol::{
    Condition, ConditionStatus, EventSeverity, NodeDesiredState, NodeEvent, ObjectKind,
    ObjectStatus, Phase, RuntimeSpec, WorkloadSpec, new_id, now_rfc3339,
};
use tracing::warn;

const DESIRED_STATE_FILE: &str = "desired-state.json";

const UNSUPPORTED_MESSAGE: &str = "execution not yet implemented in this build";

pub struct ReconcilePlan {
    pub statuses: Vec<ObjectStatus>,
    pub event: NodeEvent,
    /// Multi-line, indented summary of every desired object — same
    /// Display-block idea as `transport::intent::JobIntent`.
    pub block: String,
}

pub fn plan(state: &NodeDesiredState) -> ReconcilePlan {
    let mut statuses = Vec::with_capacity(state.runtimes.len() + state.workloads.len());
    let mut lines = Vec::new();

    for runtime in &state.runtimes {
        statuses.push(runtime_status(runtime));
        lines.push(describe_runtime(runtime));
    }
    for workload in &state.workloads {
        statuses.push(pending_status(
            ObjectKind::Workload,
            &workload.meta.id,
            &workload.meta.project_id,
            &workload.meta.node_id,
            workload.meta.generation,
        ));
        lines.push(describe_workload(workload));
    }

    let block = if lines.is_empty() {
        "  (no runtimes or workloads desired)".to_string()
    } else {
        lines.join("\n")
    };

    let event = NodeEvent {
        id: new_id(),
        node_id: state.node_id.clone(),
        project_id: None,
        object_id: None,
        generation: Some(state.generation),
        severity: EventSeverity::Info,
        reason: "DesiredStateReceived".to_string(),
        message: format!(
            "generation {}: {} runtime(s), {} workload(s), none executed (not yet implemented)",
            state.generation,
            state.runtimes.len(),
            state.workloads.len()
        ),
        at: now_rfc3339(),
    };

    ReconcilePlan {
        statuses,
        event,
        block,
    }
}

// Only expose addresses on the opt-in live flow channel.
static FLOW_ADDRESSES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

pub(super) fn flow_addresses() -> serde_json::Value {
    let addresses = FLOW_ADDRESSES.lock().unwrap_or_else(|e| e.into_inner());
    serde_json::json!(&*addresses)
}

/// Applies a full desired-state snapshot and returns observed status for every
/// resource. The last snapshot is retained until stale-resource cleanup
/// succeeds, so a reconnect can retry removals after a failed reconcile.
pub async fn apply(state: &NodeDesiredState) -> (Vec<ObjectStatus>, NodeEvent) {
    let previous = load_desired_state().await;
    let mut stale_resources_removed = true;

    let desired_runtime_ids = state
        .runtimes
        .iter()
        .map(|runtime| runtime.meta.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let desired_workload_ids = state
        .workloads
        .iter()
        .map(|workload| workload.meta.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut statuses = Vec::new();
    if let Some(previous) = previous {
        for workload in previous
            .workloads
            .iter()
            .filter(|workload| !desired_workload_ids.contains(workload.meta.id.as_str()))
        {
            if let Err(error) = super::execution::remove_workload(workload).await {
                stale_resources_removed = false;
                warn!(workload_id = %workload.meta.id, error = %error, "failed to remove stale workload");
                statuses.push(failed_status(
                    ObjectKind::Workload,
                    &workload.meta.id,
                    &workload.meta.project_id,
                    Some(&workload.spec.runtime_id),
                    &workload.meta.node_id,
                    workload.meta.generation,
                    "DestroyFailed",
                    &error.to_string(),
                ));
            }
        }
        for runtime in previous
            .runtimes
            .iter()
            .filter(|runtime| !desired_runtime_ids.contains(runtime.meta.id.as_str()))
        {
            if let Err(error) = super::execution::remove_runtime(&runtime.meta.id).await {
                stale_resources_removed = false;
                warn!(runtime_id = %runtime.meta.id, error = %error, "failed to remove stale runtime");
                statuses.push(failed_status(
                    ObjectKind::Runtime,
                    &runtime.meta.id,
                    &runtime.meta.project_id,
                    None,
                    &runtime.meta.node_id,
                    runtime.meta.generation,
                    "DestroyFailed",
                    &error.to_string(),
                ));
            }
        }
    }

    let mut addresses = Vec::new();
    let mut runtime_ready = std::collections::HashMap::new();
    for runtime in &state.runtimes {
        let status = match super::execution::reconcile_runtime(runtime).await {
            Ok(observed) => {
                for ip in &observed.addresses {
                    addresses.push((runtime.meta.id.clone(), ip.to_string()));
                }
                runtime_ready.insert(runtime.meta.id.clone(), observed.ready);
                let primary = observed.addresses.iter().find(|ip| ip.is_ipv4()).map(ToString::to_string);
                runtime_status_observed(runtime, observed.ready, primary.as_deref())
            }
            Err(error) => {
                runtime_ready.insert(runtime.meta.id.clone(), false);
                let reason = runtime_failure_reason(runtime);
                failed_status(
                    ObjectKind::Runtime,
                    &runtime.meta.id,
                    &runtime.meta.project_id,
                    None,
                    &runtime.meta.node_id,
                    runtime.meta.generation,
                    reason,
                    &error.to_string(),
                )
            }
        };
        let level = if matches!(status.phase, Phase::Ready) {
            "info"
        } else {
            "error"
        };
        let lifecycle_message = status
            .last_error
            .as_ref()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| {
                format!(
                    "generation={} image={} power={:?}",
                    runtime.meta.generation, runtime.spec.image, runtime.spec.power
                )
            });
        let _ = crate::logs::append_lifecycle(
            level,
            "runtime",
            Some(&runtime.meta.id),
            None,
            None,
            "reconcile_runtime",
            if matches!(status.phase, Phase::Ready) {
                "ready"
            } else {
                "failed"
            },
            None,
            &lifecycle_message,
        );
        statuses.push(status);
    }

    addresses.truncate(1024);
    *FLOW_ADDRESSES.lock().unwrap_or_else(|e| e.into_inner()) = addresses;
    for workload in &state.workloads {
        let status = if !runtime_ready
            .get(&workload.spec.runtime_id)
            .copied()
            .unwrap_or(false)
        {
            failed_status(
                ObjectKind::Workload,
                &workload.meta.id,
                &workload.meta.project_id,
                Some(&workload.spec.runtime_id),
                &workload.meta.node_id,
                workload.meta.generation,
                "RuntimeNotReady",
                "workload runtime is not ready",
            )
        } else {
            match super::execution::reconcile_workload(workload).await {
                Ok(observed) => workload_status(workload, observed.ready, observed.services),
                Err(error) => failed_status(
                    ObjectKind::Workload,
                    &workload.meta.id,
                    &workload.meta.project_id,
                    Some(&workload.spec.runtime_id),
                    &workload.meta.node_id,
                    workload.meta.generation,
                    "StartFailed",
                    &error.to_string(),
                ),
            }
        };
        let level = if matches!(status.phase, Phase::Ready) {
            "info"
        } else {
            "error"
        };
        let lifecycle_message = status
            .last_error
            .as_ref()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| {
                format!(
                    "generation={} revision={}",
                    workload.meta.generation, workload.spec.definition_revision
                )
            });
        let _ = crate::logs::append_lifecycle(
            level,
            "workload",
            Some(&workload.meta.id),
            None,
            None,
            "reconcile_workload",
            if matches!(status.phase, Phase::Ready) {
                "ready"
            } else {
                "failed"
            },
            None,
            &lifecycle_message,
        );
        statuses.push(status);
    }

    if stale_resources_removed {
        if let Err(error) = save_desired_state(state).await {
            warn!(error = %error, "failed to persist desired state");
        }
    }

    let failed = statuses
        .iter()
        .filter(|status| matches!(status.phase, Phase::Failed))
        .count();
    let event = NodeEvent {
        id: new_id(),
        node_id: state.node_id.clone(),
        project_id: None,
        object_id: None,
        generation: Some(state.generation),
        severity: if failed == 0 {
            EventSeverity::Info
        } else {
            EventSeverity::Error
        },
        reason: if failed == 0 {
            "DesiredStateApplied".into()
        } else {
            "DesiredStateFailed".into()
        },
        message: format!(
            "generation {}: {} runtime(s), {} workload(s), {} failed",
            state.generation,
            state.runtimes.len(),
            state.workloads.len(),
            failed
        ),
        at: now_rfc3339(),
    };
    (statuses, event)
}

fn runtime_failure_reason(runtime: &RuntimeSpec) -> &'static str {
    if matches!(
        runtime.spec.runtime_type,
        super::protocol::RuntimeType::Microvm
    ) {
        return "Unsupported";
    }
    if super::execution::validate_runtime_spec(runtime).is_err() {
        return "InvalidSpec";
    }
    if matches!(runtime.spec.power, super::protocol::PowerState::Stopped) {
        return "RuntimeUnavailable";
    }
    "StartFailed"
}

pub async fn load_desired_state() -> Option<NodeDesiredState> {
    load_desired_state_from(&crate::config::agent_state_dir().ok()?).await
}

async fn load_desired_state_from(directory: &std::path::Path) -> Option<NodeDesiredState> {
    let path = directory.join(DESIRED_STATE_FILE);
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn save_desired_state(state: &NodeDesiredState) -> anyhow::Result<()> {
    save_desired_state_to(state, &crate::config::agent_state_dir()?).await
}

async fn save_desired_state_to(
    state: &NodeDesiredState,
    directory: &std::path::Path,
) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&directory).await?;
    let path = directory.join(DESIRED_STATE_FILE);
    let temporary = directory.join(format!("{DESIRED_STATE_FILE}.tmp"));
    tokio::fs::write(&temporary, serde_json::to_vec(state)?).await?;
    tokio::fs::rename(temporary, path).await?;
    Ok(())
}

fn runtime_status_observed(
    runtime: &RuntimeSpec,
    ready: bool,
    address: Option<&str>,
) -> ObjectStatus {
    let stopped = matches!(runtime.spec.power, super::protocol::PowerState::Stopped);
    ObjectStatus {
        id: runtime.meta.id.clone(),
        project_id: Some(runtime.meta.project_id.clone()),
        runtime_id: None,
        kind: ObjectKind::Runtime,
        node_id: runtime.meta.node_id.clone(),
        observed_generation: runtime.meta.generation,
        phase: if ready {
            Phase::Ready
        } else {
            Phase::Progressing
        },
        conditions: vec![Condition {
            condition_type: "Available".into(),
            status: if ready {
                ConditionStatus::True
            } else {
                ConditionStatus::False
            },
            reason: Some(
                if stopped {
                    "Stopped"
                } else if ready {
                    "Ready"
                } else {
                    "RuntimeNotReady"
                }
                .into(),
            ),
            message: Some(if stopped {
                "runtime is stopped".into()
            } else if let Some(address) = address {
                format!("runtime is ready at {address}")
            } else {
                "runtime is ready".into()
            }),
            last_transition_at: now_rfc3339(),
        }],
        services: None,
        last_error: None,
        reported_at: now_rfc3339(),
    }
}

fn workload_status(
    workload: &WorkloadSpec,
    ready: bool,
    services: Vec<super::protocol::ServiceStatus>,
) -> ObjectStatus {
    ObjectStatus {
        id: workload.meta.id.clone(),
        project_id: Some(workload.meta.project_id.clone()),
        runtime_id: Some(workload.spec.runtime_id.clone()),
        kind: ObjectKind::Workload,
        node_id: workload.meta.node_id.clone(),
        observed_generation: workload.meta.generation,
        phase: if ready { Phase::Ready } else { Phase::Degraded },
        conditions: vec![Condition {
            condition_type: "RolloutComplete".into(),
            status: if ready {
                ConditionStatus::True
            } else {
                ConditionStatus::False
            },
            reason: Some(if ready { "Ready" } else { "HealthCheckFailed" }.into()),
            message: Some(
                if ready {
                    "all services are running"
                } else {
                    "one or more services are not healthy"
                }
                .into(),
            ),
            last_transition_at: now_rfc3339(),
        }],
        services: Some(services),
        last_error: None,
        reported_at: now_rfc3339(),
    }
}

fn failed_status(
    kind: ObjectKind,
    id: &str,
    project_id: &str,
    runtime_id: Option<&str>,
    node_id: &str,
    generation: u64,
    reason: &str,
    message: &str,
) -> ObjectStatus {
    ObjectStatus {
        id: id.to_owned(),
        project_id: Some(project_id.to_owned()),
        runtime_id: runtime_id.map(str::to_owned),
        kind,
        node_id: node_id.to_owned(),
        observed_generation: generation,
        phase: Phase::Failed,
        conditions: vec![Condition {
            condition_type: "Available".into(),
            status: ConditionStatus::False,
            reason: Some(reason.to_owned()),
            message: Some(message.to_owned()),
            last_transition_at: now_rfc3339(),
        }],
        services: None,
        last_error: Some(super::protocol::LastError {
            reason: reason.to_owned(),
            message: message.to_owned(),
            at: now_rfc3339(),
        }),
        reported_at: now_rfc3339(),
    }
}

fn pending_status(
    kind: ObjectKind,
    id: &str,
    project_id: &str,
    node_id: &str,
    generation: u64,
) -> ObjectStatus {
    ObjectStatus {
        id: id.to_string(),
        project_id: Some(project_id.to_owned()),
        runtime_id: None,
        kind,
        node_id: node_id.to_string(),
        observed_generation: generation,
        phase: Phase::Pending,
        conditions: vec![Condition {
            condition_type: "Available".to_string(),
            status: ConditionStatus::False,
            reason: Some("Unsupported".to_string()),
            message: Some(UNSUPPORTED_MESSAGE.to_string()),
            last_transition_at: now_rfc3339(),
        }],
        services: None,
        last_error: None,
        reported_at: now_rfc3339(),
    }
}

fn runtime_status(runtime: &RuntimeSpec) -> ObjectStatus {
    let ready = false;
    ObjectStatus {
        id: runtime.meta.id.clone(),
        project_id: Some(runtime.meta.project_id.clone()),
        runtime_id: None,
        kind: ObjectKind::Runtime,
        node_id: runtime.meta.node_id.clone(),
        observed_generation: runtime.meta.generation,
        phase: if ready { Phase::Ready } else { Phase::Pending },
        conditions: vec![Condition {
            condition_type: "Available".to_string(),
            status: if ready {
                ConditionStatus::True
            } else {
                ConditionStatus::False
            },
            reason: Some(
                if ready {
                    "Available"
                } else {
                    "RuntimeNotReady"
                }
                .to_string(),
            ),
            message: Some(
                if ready {
                    "runtime is available"
                } else {
                    "runtime has not yet been observed"
                }
                .to_string(),
            ),
            last_transition_at: now_rfc3339(),
        }],
        services: None,
        last_error: None,
        reported_at: now_rfc3339(),
    }
}

fn describe_runtime(runtime: &RuntimeSpec) -> String {
    format!(
        "  runtime {} (project {}, generation {}): type={:?} image={} power={:?}",
        runtime.meta.id,
        runtime.meta.project_id,
        runtime.meta.generation,
        runtime.spec.runtime_type,
        runtime.spec.image,
        runtime.spec.power,
    )
}

fn describe_workload(workload: &WorkloadSpec) -> String {
    let services = workload
        .spec
        .services
        .iter()
        .map(|service| format!("{}={}", service.name, service.image))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "  workload {} (project {}, runtime {}, generation {}): {} service(s): {}",
        workload.meta.id,
        workload.meta.project_id,
        workload.spec.runtime_id,
        workload.meta.generation,
        workload.spec.services.len(),
        services,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::protocol::{
        NetworkSpec, ObjectMeta, PowerState, Resources, RestartPolicy, RolloutSpec,
        RolloutStrategy, RuntimeSpecBody, RuntimeType, ServiceSpec, WorkloadSpecBody,
    };
    use std::collections::HashMap;

    fn runtime(id: &str, generation: u64) -> RuntimeSpec {
        RuntimeSpec {
            api_version: "statix.node/v1".to_string(),
            kind: "Runtime".to_string(),
            meta: ObjectMeta {
                id: id.to_string(),
                project_id: "p1".to_string(),
                node_id: "n1".to_string(),
                generation,
                labels: HashMap::new(),
            },
            spec: RuntimeSpecBody {
                runtime_type: RuntimeType::Lxc,
                image: "ubuntu:24.04".to_string(),
                resources: Resources {
                    cpu: 2.0,
                    memory_mb: 4096,
                    disk_gb: 20,
                    gpu: None,
                },
                power: PowerState::Running,
                console: None,
            },
        }
    }

    fn workload(id: &str, runtime_id: &str, services: Vec<&str>) -> WorkloadSpec {
        WorkloadSpec {
            api_version: "statix.node/v1".to_string(),
            kind: "Workload".to_string(),
            meta: ObjectMeta {
                id: id.to_string(),
                project_id: "p1".to_string(),
                node_id: "n1".to_string(),
                generation: 1,
                labels: HashMap::new(),
            },
            spec: WorkloadSpecBody {
                runtime_id: runtime_id.to_string(),
                engine: "docker".to_string(),
                definition_revision: 7,
                networks: HashMap::from([("default".to_string(), NetworkSpec { internal: false })]),
                services: services
                    .into_iter()
                    .map(|name| ServiceSpec {
                        name: name.to_string(),
                        image: format!("{name}:latest"),
                        command: None,
                        entrypoint: None,
                        env: HashMap::new(),
                        secrets: Vec::new(),
                        mounts: Vec::new(),
                        ports: Vec::new(),
                        expose: None,
                        networks: vec!["default".to_string()],
                        restart: RestartPolicy::UnlessStopped,
                        healthcheck: None,
                        limits: None,
                        depends_on: Vec::new(),
                    })
                    .collect(),
                rollout: RolloutSpec {
                    strategy: RolloutStrategy::Recreate,
                    health_timeout_sec: 120,
                    auto_rollback: true,
                },
            },
        }
    }

    #[test]
    fn plans_runtime_status_and_rejects_workloads() {
        let state = NodeDesiredState {
            node_id: "n1".to_string(),
            generation: 3,
            runtimes: vec![runtime("r1", 1)],
            workloads: vec![workload("w1", "r1", vec!["api", "worker"])],
        };

        let plan = plan(&state);

        assert_eq!(plan.statuses.len(), 2);
        assert!(matches!(plan.statuses[0].phase, Phase::Pending));
        assert_eq!(
            plan.statuses[0].conditions[0].reason.as_deref(),
            Some("RuntimeNotReady")
        );
        assert!(matches!(plan.statuses[1].phase, Phase::Pending));
        assert_eq!(
            plan.statuses[1].conditions[0].reason.as_deref(),
            Some("Unsupported")
        );
        assert_eq!(plan.event.generation, Some(3));
        assert!(plan.event.message.contains("1 runtime(s), 1 workload(s)"));
    }

    #[test]
    fn block_lists_runtime_and_workload_services() {
        let state = NodeDesiredState {
            node_id: "n1".to_string(),
            generation: 1,
            runtimes: vec![runtime("r1", 1)],
            workloads: vec![workload("w1", "r1", vec!["api"])],
        };

        let block = plan(&state).block;

        assert!(block.contains("runtime r1"));
        assert!(block.contains("workload w1"));
        assert!(block.contains("api=api:latest"));
        assert!(block.lines().all(|line| line.starts_with("  ")));
    }

    #[test]
    fn empty_desired_state_produces_no_statuses_and_a_placeholder_block() {
        let state = NodeDesiredState {
            node_id: "n1".to_string(),
            generation: 0,
            runtimes: Vec::new(),
            workloads: Vec::new(),
        };

        let plan = plan(&state);

        assert!(plan.statuses.is_empty());
        assert_eq!(plan.block, "  (no runtimes or workloads desired)");
    }

    #[test]
    fn unsupported_microvm_is_reported_as_unsupported() {
        let mut spec = runtime("r1", 1);
        spec.spec.runtime_type = RuntimeType::Microvm;

        assert_eq!(runtime_failure_reason(&spec), "Unsupported");
        let status = failed_status(
            ObjectKind::Runtime,
            &spec.meta.id,
            &spec.meta.project_id,
            None,
            &spec.meta.node_id,
            spec.meta.generation,
            runtime_failure_reason(&spec),
            "runtime type is not supported by this agent build",
        );
        assert!(matches!(status.phase, Phase::Failed));
        assert_eq!(status.last_error.unwrap().reason, "Unsupported");
    }

    #[test]
    fn invalid_runtime_image_is_reported_as_invalid_spec() {
        let mut spec = runtime("r1", 1);
        spec.spec.image = "not-an-image-reference".into();

        assert_eq!(runtime_failure_reason(&spec), "InvalidSpec");
    }

    #[test]
    fn runtime_operation_errors_are_reported_as_failed_with_the_command_error() {
        let spec = runtime("r1", 1);
        let status = failed_status(
            ObjectKind::Runtime,
            &spec.meta.id,
            &spec.meta.project_id,
            None,
            &spec.meta.node_id,
            spec.meta.generation,
            runtime_failure_reason(&spec),
            "start LXC runtime failed (exit status: 1): cgroup setup failed",
        );

        assert!(matches!(status.phase, Phase::Failed));
        assert_eq!(status.last_error.as_ref().unwrap().reason, "StartFailed");
        assert!(
            status
                .last_error
                .as_ref()
                .unwrap()
                .message
                .contains("cgroup setup failed")
        );
    }

    #[tokio::test]
    async fn desired_state_survives_restart_and_partial_persistence_write() {
        let directory = std::env::temp_dir().join(format!("statix-reconcile-{}", new_id()));
        let state = NodeDesiredState {
            node_id: "n1".into(),
            generation: 12,
            runtimes: vec![runtime("r1", 7)],
            workloads: vec![workload("w1", "r1", vec!["api"])],
        };

        save_desired_state_to(&state, &directory).await.unwrap();
        let restored = load_desired_state_from(&directory).await.unwrap();
        assert_eq!(restored.generation, state.generation);
        assert_eq!(restored.runtimes[0].meta.id, state.runtimes[0].meta.id);
        assert_eq!(restored.workloads[0].spec.definition_revision, 7);

        // Simulate process interruption after writing the temporary file but
        // before the atomic rename. Restart must still load the last complete
        // desired state.
        tokio::fs::write(directory.join("desired-state.json.tmp"), b"partial")
            .await
            .unwrap();
        let recovered = load_desired_state_from(&directory).await.unwrap();
        assert_eq!(recovered.generation, state.generation);
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the isolated Ubuntu dev VM with LXC, Docker, and the Statix LXC helper installed"]
    async fn vm_reconciles_lxc_and_docker_lifecycle_idempotently() {
        let state_dir = std::env::temp_dir().join(format!("statix-agent-vm-test-{}", new_id()));
        tokio::fs::create_dir_all(&state_dir).await.unwrap();
        // The helper uses this private state directory for LXC storage; keep
        // the test separate from the persistent development agent identity.
        unsafe {
            std::env::set_var("STATIX_AGENT_STATE_DIR", &state_dir);
            std::env::set_var(
                "STATIX_LXC_HELPER_PATH",
                "/usr/local/bin/statix-agent-lxc-helper",
            );
        }

        let runtime_id = format!("vmtest{}", new_id());
        let mut runtime = runtime(&runtime_id, 1);
        runtime.spec.resources.memory_mb = 1024;
        runtime.spec.resources.cpu = 1.0;
        let workload_id = format!("vmwork{}", new_id());
        let mut workload = workload(&workload_id, &runtime_id, vec!["worker"]);
        workload.spec.services[0].image = "busybox:1.36".into();
        workload.spec.services[0].command =
            Some(vec!["sh".into(), "-c".into(), "sleep 600".into()]);

        let result: anyhow::Result<()> = async {
            let first = NodeDesiredState {
                node_id: "n1".into(),
                generation: 1,
                runtimes: vec![runtime.clone()],
                workloads: vec![workload.clone()],
            };
            let (statuses, _) = apply(&first).await;
            assert!(
                matches!(statuses[0].phase, Phase::Ready),
                "runtime: {:?}",
                statuses[0]
            );
            assert!(
                matches!(statuses[1].phase, Phase::Ready),
                "workload: {:?}",
                statuses[1]
            );
            let first_container = statuses[1].services.as_ref().unwrap()[0]
                .container_id
                .clone()
                .expect("Docker should report a container ID");

            // Exercise the same PTY backend used by the transport.
            let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
            let (input_tx, input_rx) = std::sync::mpsc::channel();
            let console = tokio::spawn(super::super::console::run(
                super::super::protocol::ConsoleOpenBody {
                    session_id: "vm-console".into(),
                    runtime_id: runtime_id.clone(),
                    cols: 91,
                    rows: 31,
                },
                out_tx,
                input_rx,
                input_tx.clone(),
            ));
            let opened = tokio::time::timeout(std::time::Duration::from_secs(30), out_rx.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("console channel closed"))?;
            assert!(matches!(
                opened,
                super::super::session::OutboundMessage::ConsoleOpened(_)
            ));
            input_tx.send(super::super::console::Command::Data(
                "whoami; tty; stty size; echo PTY_CHECK_DONE\n".into(),
            ))?;
            let mut output = String::new();
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(message) = out_rx.recv().await {
                    if let super::super::session::OutboundMessage::ConsoleData(data) = message {
                        output.push_str(&data.data);
                        if output.contains("\r\nPTY_CHECK_DONE\r\n") {
                            break;
                        }
                    }
                }
            })
            .await?;
            assert!(output.contains("statix\r\n"), "{output}");
            assert!(output.contains("/dev/pts/"), "{output}");
            assert!(output.contains("31 91"), "{output}");
            input_tx.send(super::super::console::Command::Resize(101, 41))?;
            input_tx.send(super::super::console::Command::Data(
                "stty size; exit\n".into(),
            ))?;
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(message) = out_rx.recv().await {
                    match message {
                        super::super::session::OutboundMessage::ConsoleData(data) => {
                            output.push_str(&data.data)
                        }
                        super::super::session::OutboundMessage::ConsoleClose(_) => break,
                        _ => {}
                    }
                }
            })
            .await?;
            assert!(output.contains("41 101"), "{output}");
            console.await?;
            assert!(!state_dir.join("consoles").join(&runtime_id).exists());

            let persisted = load_desired_state_from(&state_dir).await.unwrap();
            assert_eq!(persisted.generation, 1);

            let (again, _) = apply(&first).await;
            assert_eq!(
                again[1].services.as_ref().unwrap()[0]
                    .container_id
                    .as_deref(),
                Some(first_container.as_str()),
                "applying the same desired snapshot must not recreate its container"
            );

            workload.spec.services[0].command =
                Some(vec!["sh".into(), "-c".into(), "sleep 601".into()]);
            let updated = NodeDesiredState {
                node_id: "n1".into(),
                generation: 2,
                runtimes: vec![runtime.clone()],
                workloads: vec![workload],
            };
            let (updated_status, _) = apply(&updated).await;
            assert!(matches!(updated_status[1].phase, Phase::Ready));
            assert_ne!(
                updated_status[1].services.as_ref().unwrap()[0]
                    .container_id
                    .as_deref(),
                Some(first_container.as_str()),
                "a changed compose command must recreate the container"
            );

            let without_workload = NodeDesiredState {
                node_id: "n1".into(),
                generation: 3,
                runtimes: vec![runtime.clone()],
                workloads: Vec::new(),
            };
            let (shutdown, _) = apply(&without_workload).await;
            assert!(matches!(shutdown[0].phase, Phase::Ready));

            let mut stopped_runtime = runtime.clone();
            stopped_runtime.spec.power = PowerState::Stopped;
            let stopped = NodeDesiredState {
                node_id: "n1".into(),
                generation: 4,
                runtimes: vec![stopped_runtime],
                workloads: Vec::new(),
            };
            let (stopped_status, _) = apply(&stopped).await;
            assert_eq!(
                stopped_status[0].conditions[0].reason.as_deref(),
                Some("Stopped")
            );
            assert_eq!(
                super::super::execution::lxc_state(&format!("statix-{runtime_id}"))
                    .await?
                    .as_deref(),
                Some("STOPPED")
            );

            let interrupted = NodeDesiredState {
                node_id: "n1".into(),
                generation: 5,
                runtimes: Vec::new(),
                workloads: Vec::new(),
            };
            unsafe {
                std::env::set_var(
                    "STATIX_LXC_HELPER_PATH",
                    state_dir.join("unapproved-helper"),
                );
            }
            let (interrupted_status, _) = apply(&interrupted).await;
            assert_eq!(interrupted_status.len(), 1);
            assert_eq!(
                interrupted_status[0]
                    .last_error
                    .as_ref()
                    .map(|error| error.reason.as_str()),
                Some("DestroyFailed")
            );
            assert_eq!(
                load_desired_state_from(&state_dir)
                    .await
                    .unwrap()
                    .generation,
                4,
                "failed cleanup must retain the previous snapshot for retry"
            );

            unsafe {
                std::env::set_var(
                    "STATIX_LXC_HELPER_PATH",
                    "/usr/local/bin/statix-agent-lxc-helper",
                );
            }
            let recovered = NodeDesiredState {
                generation: 6,
                ..interrupted
            };
            apply(&recovered).await;
            assert!(
                super::super::execution::lxc_state(&format!("statix-{runtime_id}"))
                    .await?
                    .is_none(),
                "resources absent from desired state must be removed"
            );
            assert!(!state_dir.join("consoles").join(&runtime_id).exists());
            Ok(())
        }
        .await;

        if result.is_err() {
            unsafe {
                std::env::set_var(
                    "STATIX_LXC_HELPER_PATH",
                    "/usr/local/bin/statix-agent-lxc-helper",
                );
            }
            let empty = NodeDesiredState {
                node_id: "n1".into(),
                generation: u64::MAX,
                runtimes: Vec::new(),
                workloads: Vec::new(),
            };
            let _ = apply(&empty).await;
        }
        let _ = tokio::process::Command::new("sudo")
            .args(["-n", "rm", "-rf", "--"])
            .arg(&state_dir)
            .status()
            .await;
        result.unwrap();
    }
}
