//! A small expiring compartment of the encrypted owner's notebook. Generic
//! note search, research, exports and setup reminders cannot select these rows.

use super::*;

const LIMIT: usize = 16;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ticket {
    pub(super) id: ContentDigest,
    pub(super) binding: Binding,
    pub(super) scope: ContentDigest,
    pub(super) expires: Timestamp,
    pub(super) retain: bool,
    pub(super) lessons: bool,
    pub(super) only_alerts: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub(super) enum Delivery {
    Reserved,
    NoAlert,
    Delivered,
    Retained {
        summary: Summary,
        lesson: Option<Lesson>,
        observed_at: Timestamp,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) ticket: Ticket,
    pub(super) result: Delivery,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(in crate::personal_uia_workbench) struct History(Vec<Entry>);

impl History {
    pub(in crate::personal_uia_workbench) fn empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(in crate::personal_uia_workbench) fn valid(&self, enrolled: &[Binding]) -> bool {
        self.0.len() <= LIMIT
            && self.0.iter().enumerate().all(|(i, row)| {
                let ticket = &row.ticket;
                enrolled.contains(&ticket.binding)
                    && (!ticket.lessons || ticket.retain)
                    && self.0[..i].iter().all(|prev| prev.ticket.id != ticket.id)
                    && match row.result {
                        Delivery::Reserved => true,
                        Delivery::NoAlert => ticket.only_alerts,
                        Delivery::Delivered => !ticket.retain,
                        Delivery::Retained {
                            lesson,
                            observed_at,
                            summary,
                        } => {
                            ticket.retain
                                && (lesson.is_none() || ticket.lessons)
                                && observed_at < ticket.expires
                                && (!ticket.only_alerts || summary.observation().actionable())
                        }
                    }
            })
    }
    pub(in crate::personal_uia_workbench) fn withdraw(&mut self, previous: &Binding) {
        self.0.retain(|row| &row.ticket.binding != previous);
    }
    pub(in crate::personal_uia_workbench) fn prune(&mut self, now: Timestamp) {
        self.0.retain(|row| now < row.ticket.expires);
    }

    pub(super) fn reserve(&mut self, ticket: Ticket, now: Timestamp) -> Result<()> {
        self.prune(now);
        if self.0.len() >= LIMIT || self.0.iter().any(|entry| entry.ticket.id == ticket.id) {
            return Err(HostError::Busy(
                "Diagnosebeleg ist bereits verbraucht oder das befristete Diagnosefach ist voll."
                    .into(),
            ));
        }
        self.0.push(Entry {
            ticket,
            result: Delivery::Reserved,
        });
        Ok(())
    }

    pub(super) fn get_mut(
        &mut self,
        id: ContentDigest,
        binding: &Binding,
        now: Timestamp,
    ) -> Result<&mut Entry> {
        self.0
            .iter_mut()
            .find(|row| {
                row.ticket.id == id && &row.ticket.binding == binding && row.ticket.expires > now
            })
            .ok_or(HostError::Revoked)
    }

    pub(super) fn forget(&mut self, id: ContentDigest, binding: &Binding) -> Result<()> {
        let index = self
            .0
            .iter()
            .position(|row| row.ticket.id == id && &row.ticket.binding == binding)
            .ok_or(HostError::NotFound)?;
        self.0.remove(index);
        Ok(())
    }

    pub(super) fn previous(
        &self,
        ticket: &Ticket,
        summary: Summary,
        now: Timestamp,
    ) -> Option<(ContentDigest, Lesson)> {
        if !ticket.lessons {
            return None;
        }
        self.0.iter().rev().find_map(|row| {
            if row.ticket.id == ticket.id
                || !row.ticket.lessons
                || row.ticket.expires <= now
                || ticket.binding != row.ticket.binding
                || ticket.scope != row.ticket.scope
            {
                return None;
            }
            match row.result {
                Delivery::Retained {
                    summary: prior,
                    lesson: Some(lesson),
                    observed_at,
                } if observed_at <= now && prior.observation() == summary.observation() => {
                    Some((row.ticket.id, lesson))
                }
                _ => None,
            }
        })
    }
}
