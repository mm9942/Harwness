//! One-shot in-process observer for a crash test. No environment hooks,
//! control files, changed write ordering or synthetic persistence calls.

use super::{StoredJob, TriggerOccurrence, TriggerSchedule};
use std::cell::RefCell;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Point {
    Outbox,
    Job,
}

type Observer = Box<dyn FnOnce(&TriggerSchedule, &TriggerOccurrence, &StoredJob)>;

thread_local! {
    static OBSERVER: RefCell<Option<(Point, Observer)>> = const { RefCell::new(None) };
}

pub fn on_next(
    point: Point,
    observer: impl FnOnce(&TriggerSchedule, &TriggerOccurrence, &StoredJob) + 'static,
) {
    OBSERVER.with_borrow_mut(|slot| *slot = Some((point, Box::new(observer))));
}

pub(super) fn arrive(
    point: Point,
    schedule: &TriggerSchedule,
    occurrence: &TriggerOccurrence,
    job: &StoredJob,
) {
    let observer = OBSERVER.with_borrow_mut(|slot| slot.take_if(|(at, _)| *at == point));
    if let Some((_, observe)) = observer {
        observe(schedule, occurrence, job);
    }
}
