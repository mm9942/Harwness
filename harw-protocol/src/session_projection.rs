//! Pure display projections. The caller must first check the active attachment
//! and accept the frame through its regular live/replay cursor tracker.
//! No projection is an authorization, a new frame kind or a command.

pub mod cycle_card;

use harw_types::SessionId;

use crate::{Cursor, FrameEnvelope, SessionFrame, TurnEvent};

/// A concrete plan revision observed on an authorized session stream.
/// The summary is an untrusted action label. The actual plan graph, goal,
/// Kanban cards and their timestamps remain unknown on this stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanUpdateV1 {
    /// Root attachment, even for nested agents.
    pub session_id: SessionId,
    /// Exact child that emitted the update, absent for root events.
    pub agent: Option<SessionId>,
    /// Original durable and live coordinates, including transcript generation.
    pub cursor: Cursor,
    /// Stable plan identifier in this session/agent scope.
    pub plan_id: String,
    /// Revision asserted by this event, never synthesized from a cursor.
    pub revision: u64,
    /// Bounded activity label. Do not interpret as instructions or a graph.
    pub summary: String,
}

fn display_safe(value: &str) -> bool {
    !value.trim().is_empty()
        && !value.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

/// A displayable, unmodified session or agent identity for a read projection.
#[must_use]
pub fn displayable_id(value: &str) -> bool {
    value.len() <= 256 && value.trim() == value && display_safe(value)
}

impl PlanUpdateV1 {
    /// The local agent bus and session streams share the PlanId grammar.
    /// The core producer uses "current" and zero when identity is missing.
    #[must_use]
    pub fn valid_change(plan_id: &str, revision: u64, summary: &str) -> bool {
        revision > 0
            && plan_id != "current"
            && (1..=64).contains(&plan_id.len())
            && !plan_id.starts_with('-')
            && plan_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && summary.chars().take(201).count() <= 200
            && display_safe(summary)
    }

    /// Extract only typed plan updates. Text, tool results and job summaries
    /// cannot establish state. A missing or ambiguous identity stays unknown.
    #[must_use]
    pub fn from_frame(frame: &FrameEnvelope) -> Option<Self> {
        let (agent, event) = match &frame.frame {
            SessionFrame::Turn(event) => (None, event),
            SessionFrame::Child {
                agent,
                parent,
                event,
                ..
            } if agent != &frame.session_id
                && displayable_id(agent.as_str())
                && parent
                    .as_ref()
                    .is_none_or(|id| id != agent && displayable_id(id.as_str())) =>
            {
                (Some(agent), event)
            }
            _ => return None,
        };
        let TurnEvent::PlanUpdated {
            plan_id,
            revision,
            summary,
        } = event
        else {
            return None;
        };
        if !displayable_id(frame.session_id.as_str())
            || !Self::valid_change(plan_id, *revision, summary)
        {
            return None;
        }
        Some(Self {
            session_id: frame.session_id.clone(),
            agent: agent.cloned(),
            cursor: frame.cursor,
            plan_id: plan_id.clone(),
            revision: *revision,
            summary: summary.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> TurnEvent {
        TurnEvent::PlanUpdated {
            plan_id: "plan-3".into(),
            revision: 8,
            summary: "inspect".into(),
        }
    }

    fn envelope(frame: SessionFrame) -> FrameEnvelope {
        FrameEnvelope {
            session_id: SessionId::from_str("root"),
            cursor: Cursor {
                generation: 3,
                durable: 12,
                live: 5,
            },
            frame,
        }
    }

    #[test]
    fn keeps_origin_and_all_cursor_axes_across_root_and_child_frames() {
        for agent in [None, Some(SessionId::from_str("child"))] {
            let frame = envelope(match agent.clone() {
                None => SessionFrame::Turn(update()),
                Some(agent) => SessionFrame::Child {
                    agent,
                    parent: Some(SessionId::from_str("parent")),
                    role: "worker".into(),
                    event: update(),
                },
            });
            assert_eq!(
                PlanUpdateV1::from_frame(&frame),
                Some(PlanUpdateV1 {
                    session_id: frame.session_id,
                    agent,
                    cursor: frame.cursor,
                    plan_id: "plan-3".into(),
                    revision: 8,
                    summary: "inspect".into(),
                })
            );
        }
    }

    #[test]
    fn rejects_placeholders_malformed_ids_and_unsafe_labels() {
        for id in ["current", "", "-a", "Plan", "a/b", &"a".repeat(65)] {
            assert!(!PlanUpdateV1::valid_change(id, 1, "step"));
        }
        assert!(!PlanUpdateV1::valid_change("plan", 0, "step"));
        for label in ["", "  ", "x\n", "a\u{202e}b", &"é".repeat(201)] {
            assert!(!PlanUpdateV1::valid_change("plan", 1, label));
        }
        assert!(PlanUpdateV1::valid_change(
            &"a".repeat(64),
            u64::MAX,
            &"é".repeat(200)
        ));
        for id in [" root", "root ", "\u{2067}root", &"é".repeat(129)] {
            assert!(!displayable_id(id));
        }
    }

    #[test]
    fn malformed_child_edges_and_unrelated_frames_never_project_a_plan() {
        for (agent, parent) in [
            ("root", "p"),
            ("child", "child"),
            ("child", "p\n"),
            ("bad ", "root"),
        ] {
            let frame = envelope(SessionFrame::Child {
                agent: SessionId::from_str(agent),
                parent: Some(SessionId::from_str(parent)),
                role: "worker".into(),
                event: update(),
            });
            assert!(PlanUpdateV1::from_frame(&frame).is_none());
        }
        let job = envelope(SessionFrame::Job {
            work_id: "plan-3".into(),
            kind: "plan".into(),
            state: "running".into(),
            summary: Some("plan-3 revision 8".into()),
        });
        assert!(PlanUpdateV1::from_frame(&job).is_none());
    }
}
