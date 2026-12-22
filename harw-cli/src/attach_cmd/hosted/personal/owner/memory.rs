//! No private text or grant decision enters chat. Each operation is
//! constrained by the exact read or change token and the current server ACL.

mod display;

use super::*;
use harwness_sdk::{
    AssistantMemoryReply as Reply, AssistantMemoryRequest, AssistantMemoryResult as Outcome,
};

fn target_scope(action: &Fact) -> Scope<'_> {
    match action {
        Fact::Overview | Fact::Search { .. } => Scope::Memory,
        Fact::Get { space, fact } => Scope::MemoryGet(space, fact),
        Fact::Save {
            space, expected: 0, ..
        } => Scope::MemoryCreate(space),
        Fact::Save {
            space,
            fact,
            expected,
            ..
        }
        | Fact::Forget {
            space,
            fact,
            expected,
        } => Scope::MemoryRecord(space, fact, *expected),
        Fact::Select { expected, .. } => Scope::MemorySelection(*expected),
        Fact::Revoke {
            space,
            fact,
            expected,
            right,
        } => Scope::MemoryRight(space, fact, *expected, *right),
    }
}

enum Approval<'a> {
    Displayed,
    Cli(Option<&'a str>),
}

impl Chat {
    pub(in super::super) async fn memory_cli(
        &mut self,
        arguments: Memory,
    ) -> Result<Report, String> {
        let (action, token, confirm) = arguments.command()?;
        self.memory_call(action, token.as_deref(), Approval::Cli(confirm.as_deref()))
            .await
    }

    pub(in super::super) async fn memory(
        &mut self,
        action: Fact,
        token: Option<&str>,
    ) -> Result<Report, String> {
        self.memory_call(action, token, Approval::Displayed).await
    }

    async fn memory_call(
        &mut self,
        action: Fact,
        token: Option<&str>,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
        let access = self.review_authority(token, target_scope(&action))?;
        let selected = self.selected()?;
        let request = AssistantMemoryRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let writes = request.action.writes();
        let limit = access.deadline;
        if writes && let Approval::Cli(confirm) = approval {
            let checksum = digest(&(
                "harw.cli.memory.confirm.v1",
                &access.context,
                token,
                &request,
            ))?;
            match confirm {
                None => {
                    let mut report = self.report(
                        self.label("personal.review_change", "Review this change"),
                        json!({
                            "state":"preview","action":request.action,"grant_revision":access.grant,
                            "sharing_revision":access.sharing,"confirmation":checksum,
                        }),
                    )?;
                    report
                        .view
                        .rows
                        .push(serde_json::to_string(&request.action).map_err(|_| CHANGED)?);
                    report.cli_notes.push(format!(
                        "Nach Prüfung mit --confirm {checksum} und denselben Daten bestätigen."
                    ));
                    report.view.valid_until = Some(limit);
                    return Ok(report);
                }
                Some(token) if token != checksum => return Err(CHANGED.into()),
                Some(_) => {}
            }
        }
        let failure = self.review_failure(writes);
        let call = self.client.memory_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let review = self
            .reviewed_until(
                reply.sharing_revision,
                start,
                reply.checked_at,
                reply.expires_at,
            )
            .map_err(|_| failure)?;
        self.memory_report(&request.action, &reply, &access.context, review)
    }
}
