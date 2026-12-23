use super::super::{MobileLearningProposal, MobileLearningScope, MobileLearningValue};
use super::{Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantLearningAction as Action, AssistantLearningField, AssistantLearningReply,
    AssistantLearningResult as Outcome, AssistantLearningScope, AssistantLearningValue,
};

pub(super) fn decision(tokens: Vec<String>, command: Command) -> Result<Action, Status> {
    let Command::Decide { index, accept } = command else {
        return Err(Status::RefreshRequired);
    };
    let review = tokens
        .into_iter()
        .nth(index as usize)
        .ok_or(Status::RefreshRequired)?;
    Ok(if accept {
        Action::Approve { review }
    } else {
        Action::Reject { review }
    })
}

macro_rules! projection {
    ($wire:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$wire> for $mobile {
            fn from(item:$wire) -> Self {
                match item { $($wire::$variant => Self::$variant),+ }
            }
        }
    };
}

projection!(
    AssistantLearningScope,
    MobileLearningScope,
    Instance,
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan
);
projection!(
    AssistantLearningValue,
    MobileLearningValue,
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art
);

pub(super) fn project(reply: AssistantLearningReply) -> Projection {
    let persona_revision = reply.persona_revision;
    let (result, next) = match reply.result {
        Outcome::Pending { rows } => {
            let (tokens, rows) = rows
                .into_iter()
                .map(|row| {
                    (
                        row.review,
                        MobileLearningProposal {
                            style: matches!(row.field, AssistantLearningField::CommunicationStyle),
                            scope: row.scope.into(),
                            value: row.value.into(),
                            prior: row.prior.map(Into::into),
                            correction: row.correction,
                        },
                    )
                })
                .unzip();
            (
                View::Proposals {
                    persona_revision,
                    rows,
                },
                Some(Binding::Proposals(tokens)),
            )
        }
        action => (
            View::Learned {
                persona_revision,
                changed: matches!(action, Outcome::Applied),
                accepted: !matches!(action, Outcome::Rejected),
            },
            None,
        ),
    };
    Projection {
        grant: reply.grant_revision,
        sharing: None,
        lifetime: valid_interval(reply.checked_at, reply.expires_at),
        result,
        next,
    }
}
