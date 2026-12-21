use super::*;
use crate::work_driver::{WorkDriverStatusOperation, WorkDriverStopOperation};

struct TestControl(SessionId, bool);

impl PersonalDriverControl for TestControl {
    fn session(&self) -> &SessionId {
        &self.0
    }

    fn allow_reviewed_stop(&self) -> bool {
        self.1
    }

    fn perform(
        &self,
        _: &JobStore,
        _: &StoredJob,
        _: Option<ContentDigest>,
    ) -> Result<OpOutput, OpError> {
        Err(unavailable())
    }
}

fn original() -> OperationRegistry {
    let mut registry = OperationRegistry::new();
    registry.register(Arc::new(WorkDriverStatusOperation));
    registry.register(Arc::new(WorkDriverStopOperation));
    registry
}

#[test]
fn missing_root_approval_never_exposes_an_ordinary_handler()
-> Result<(), Box<dyn std::error::Error>> {
    assert!(restrict_registry(&original(), None).is_empty());
    for stop in [false, true] {
        let control: Arc<dyn PersonalDriverControl> = Arc::new(TestControl(SessionId::new(), stop));
        let selection = restrict_registry(&original(), Some(&control));
        assert!(restrict_registry(&OperationRegistry::new(), Some(&control)).is_empty());
        assert!(selection.find_by_name("work_driver.enqueue").is_none());
        let status = selection
            .find_by_name("work_driver.status")
            .ok_or("status")?;
        assert_eq!(
            status.meta().surfaces,
            vec![Surface::ModelTool {
                readonly: true,
                approval: ApprovalPolicy::None,
            }]
        );
        let cancel = selection.find_by_name("work_driver.stop");
        assert_eq!(cancel.is_some(), stop);
        if let Some(operation) = cancel {
            assert_eq!(
                operation.meta().surfaces,
                vec![Surface::ModelTool {
                    readonly: false,
                    approval: ApprovalPolicy::Always,
                }]
            );
            let schema = operation.meta().args_schema.ok_or("stop schema")?();
            let fields = schema.required.ok_or("required fields")?;
            assert!(fields.iter().any(|name| name == "job_id"));
            assert!(fields.iter().any(|name| name == "stop_review"));
        }
    }
    Ok(())
}

#[test]
fn stop_accepts_only_the_review_and_job_id() {
    let token = ContentDigest::of(b"review");
    for args in [
        serde_json::json!({"job_id": "unscoped"}),
        serde_json::json!({"stop_review": token}),
        serde_json::json!({"job_id": "unscoped", "stop_review": token, "actor": "Owner"}),
        serde_json::json!({"job_id": "unscoped", "stop_review": token, "reason": "arbitrary"}),
    ] {
        assert!(serde_json::from_value::<Stop>(args).is_err());
    }
}
