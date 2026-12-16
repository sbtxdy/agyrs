use super::*;
use crate::audit::{AuditFilter, is_failure_record, query_audit};
use crate::exec::{Heartbeat, Runtime};
use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
use crate::session::admission::StaticWorkspaceProvider;
use crate::session::service::ExecutionServiceConfig;
use uuid::Uuid;

struct CancelAtLaunch(CancellationToken);

impl Heartbeat for CancelAtLaunch {
    fn beat(&self, _: &str, _: Option<&str>) {}

    fn finish(&self, phase: &str, _: Option<&str>) {
        if phase == "running" {
            self.0.cancel();
        }
    }
}

#[tokio::test]
async fn audit_distinguishes_handoff_triggers_from_timeout_and_shutdown() {
    let dir = std::env::temp_dir().join(format!("agyrs-audit-handoff-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("audit.jsonl");
    let target = AuditTarget::Path(file.clone());
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: target.clone(),
            ..Default::default()
        })),
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        spill_dir: Some(dir.join("spill")),
        audit_target: target,
        ..Default::default()
    });
    let slow = ExecuteRequest {
        command: "Start-Sleep -Seconds 30".into(),
        shell: Runtime::Pwsh,
        stdin: Some("private-input-marker".into()),
        ..Default::default()
    };
    let cancel = CancelAtLaunch(CancellationToken::new());
    let cancelled = svc
        .execute(slow.clone(), cancel.0.clone(), Some(&cancel), None)
        .await
        .unwrap();
    let elapsed = svc
        .execute(
            ExecuteRequest {
                foreground_wait_ms: Some(0),
                ..slow.clone()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    let expired = svc
        .execute(
            ExecuteRequest {
                timeout_ms: Some(2_000),
                one_shot: true,
                ..slow
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    svc.close().await;

    let events = query_audit(&file, &AuditFilter::default()).unwrap();
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("private-input-marker")
    );
    std::fs::remove_dir_all(&dir).unwrap();
    for (reply, reason) in [
        (&cancelled, "mcp_cancelled"),
        (&elapsed, "foreground_wait_elapsed"),
    ] {
        assert_eq!(reply["still_running"], true, "{reply}");
        assert_eq!(reply["timed_out"], false, "{reply}");
        let id = reply["job_id"].as_str().unwrap();
        let mut job_events = events.iter().filter(|r| r.job_id.as_deref() == Some(id));
        let mut handoffs = job_events
            .clone()
            .filter(|r| r.phase.as_deref() == Some("handoff"));
        let event = handoffs.next().expect("handoff audit");
        assert!(handoffs.next().is_none());
        assert_eq!(event.audit_id.as_deref(), reply["audit_id"].as_str());
        assert_eq!(event.reason.as_deref(), Some(reason));
        assert!(event.duration_ms.is_some());
        assert!(!is_failure_record(event));
        assert!(
            job_events
                .any(|r| r.phase.as_deref() == Some("finish")
                    && r.reason.as_deref() == Some("shutdown")),
            "{events:?}"
        );
    }
    assert_eq!(expired["timed_out"], true, "{expired}");
    assert!(expired["job_id"].is_null());
    let timeout = events
        .iter()
        .find(|r| {
            r.audit_id.as_deref() == expired["audit_id"].as_str()
                && r.phase.as_deref() == Some("finish")
        })
        .expect("timeout audit");
    assert_eq!(timeout.reason.as_deref(), Some("timeout"));
    assert!(is_failure_record(timeout));
}
