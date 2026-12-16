//! A disclosed fact may already be part of a committed assistant reply.
//! Replaying that reply on the approved route must not reopen the fact.

use std::{
    fs::File,
    io::{self, Read as _},
};

use harw_protocol::items::ContentPart;
use harw_runtime::PersonalUiaComposer;
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

use super::*;

pub(super) struct Echo {
    stale: PersonalRecallInput,
    reads: File,
}

impl Echo {
    pub(super) fn arm(model: &LoopbackModel, stale: PersonalRecallInput) -> TestResult<Self> {
        let reads = File::from(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?);
        let path = stale.store.path_for(FACT)?;
        inotify::add_watch(&reads, path.as_path(), WatchFlags::ACCESS)?;
        let previous = model
            .reply_gate
            .lock()
            .map_err(|_| "fixture reply gate poisoned")?
            .replace(ModelReply::EchoApprovedFact);
        assert!(previous.is_none());
        Ok(Self { stale, reads })
    }

    pub(super) fn assert_read(&mut self) -> TestResult {
        // Establish a positive control before the owner touches the grant.
        let mut events = [0; 4096];
        assert!(self.reads.read(&mut events)? > 0);
        Ok(())
    }

    pub(super) async fn check(
        mut self,
        composer: &mut PersonalUiaComposer,
        transcript: &InMemoryStateStore,
        model: &mut LoopbackModel,
        head: Cursor,
    ) -> TestResult {
        let session = composer.binding().canonical_session.clone();
        let before = transcript.load_history(&session).await?;
        let Some(TurnItem::AssistantMessage(answer)) = before.last() else {
            return Err("missing approved assistant reply".into());
        };
        let [ContentPart::Text { text }] = answer.content.as_slice() else {
            return Err("unexpected approved reply format".into());
        };
        assert!(text == APPROVED_BODY);
        assert_no_provider_request(&mut model.requests);

        // After the CLI inspection, also watch the retained fact directory
        // and its store root, including the index and usage metadata.
        let mut events = [0; 4096];
        let path = self.stale.store.path_for(FACT)?;
        assert!(path.is_file());
        let facts = path.parent().ok_or("missing facts directory")?;
        let root = facts.parent().ok_or("missing store root")?;
        for directory in [facts, root] {
            inotify::add_watch(
                &self.reads,
                directory,
                WatchFlags::OPEN | WatchFlags::ACCESS,
            )?;
        }
        let purpose = PersonalTurnPurpose::Converse;
        let explicit = PersonalTurnMessage {
            id: ItemId::new(),
            text: RECALL.to_owned(),
        };
        // Reusing an input opened under the old disclosure cannot prepare
        // a new recall, even with the same fact, device and processor.
        let error = composer
            .prepare_recall(head, purpose, &explicit, self.stale)
            .await
            .err()
            .ok_or("revoked recall was prepared")?;
        assert!(!error.to_string().contains(APPROVED_BODY));
        assert_no_provider_request(&mut model.requests);

        let question = "Continue with the conversation.";
        let outcome = composer
            .compose(
                &LocalLease(transcript, &session),
                head,
                purpose,
                PersonalTurnMessage {
                    id: ItemId::new(),
                    text: question.to_owned(),
                },
                CancelToken::new(),
            )
            .await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        let request = next_request(&mut model.requests).await?;
        assert_eq!(request["model"], MODEL);
        let messages = request["messages"].as_array().ok_or("missing messages")?;
        let [.., retained, follow_up] = messages.as_slice() else {
            return Err("missing assistant history and ordinary question".into());
        };
        assert!(retained["role"] == "assistant" && retained["content"] == text.as_str());
        assert!(follow_up["role"] == "user" && follow_up["content"] == question);
        let payload = request.to_string();
        assert_eq!(payload.matches(APPROVED_BODY).count(), 1);
        assert!(!payload.contains("personal.recall"));
        assert_no_provider_request(&mut model.requests);
        assert!(matches!(
            self.reads.read(&mut events),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
        let after = transcript.load_history(&session).await?;
        assert_eq!(after.len(), before.len() + 2);
        let prefix = after.items().get(..before.len()).ok_or("missing history")?;
        assert!(serde_json::to_vec(prefix)? == serde_json::to_vec(before.items())?);
        Ok(())
    }
}

pub(super) async fn revoke(
    home: &Path,
    device: &DeviceId,
    instance: &AssistantInstanceRef,
) -> TestResult {
    let home = home.to_owned();
    let device = device.as_str().to_owned();
    let id = instance.key.instance_id.as_str().to_owned();
    tokio::task::spawn_blocking(move || -> TestResult {
        let run = |action: &[&str], confirm: Option<&str>| {
            owner_recall::command(&home, &device, &id, action, "", confirm)
        };
        let action = ["revoke", "--fact", FACT];
        let preview = run(&action, None)?;
        assert_eq!(preview["state"], "preview");
        let token = preview["confirmation"]
            .as_str()
            .ok_or("missing confirmation")?;
        let applied = run(&action, Some(token))?;
        assert_eq!(applied["state"], "applied");
        assert_eq!(applied["revision"], 2);
        let status = run(&["inspect", "--fact", FACT], None)?;
        assert_eq!(status["authorization"], "revoked");
        assert_eq!(status["local_artifacts"], "present");
        for report in [preview, applied, status] {
            assert!(!report.to_string().contains(APPROVED_BODY));
        }
        Ok(())
    })
    .await?
}
