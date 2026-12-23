//! A user-initiated, assignment-only visit for the selected coordinator.
//! No triage response, inbox, message, receipt, raw finding or prompt.

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::dod::{
    AssignedAnalysis, AssignedIncidentDetail, AssignedPreserved, AssignedReference, AssignedWork,
    incident::EvidenceRef,
};
use harw_tui::{hosted::HostedConnector as _, hosted_dod::detail_lines};
use harwness_sdk::{AssignedIncident, AssignmentAdvice, DodSnapshot};
use serde_json::json;

use super::{CHANGED, Capability, Chat, Report, Snapshot, UNAVAILABLE, digest, selection_review};

fn selected<'a>(
    selected: &Snapshot,
    rows: impl Iterator<Item = &'a AssignedIncident>,
) -> Result<Vec<&'a AssignedIncident>, String> {
    let mut matched = Vec::new();
    let mut seen = BTreeSet::new();
    let mut source = None;
    for row in
        rows.filter(|row| row.assistant_instance == selected.instance.key.instance_id.as_str())
    {
        if row.assistant_name != selected.display_name
            || row.coordinator_epoch != selected.instance.coordinator.epoch.get()
            || source
                .replace(row.source.as_str())
                .is_some_and(|last| last != row.source)
            || !seen.insert((&row.sentinel, row.sequence))
            || matched.len() >= harw_protocol::dod::MAX_ASSIGNED_INCIDENTS
        {
            return Err(CHANGED.into());
        }
        matched.push(row);
    }
    matched.sort_by_key(|row| row.sequence);
    Ok(matched)
}

/// The live rows of the selected assistant. The visit has to stay open.
pub(super) fn current<'a>(
    selected_row: &Snapshot,
    page: &'a DodSnapshot,
) -> Result<Vec<&'a AssignedIncident>, String> {
    if !page.assignments_supported || page.visit_retired() {
        return Err(UNAVAILABLE.into());
    }
    let rows = selected(selected_row, page.current_assignments())?;
    // Disappearing rows during projection mean the selected lease expired.
    let expected = page
        .assignments
        .iter()
        .filter(|row| row.assistant_instance == selected_row.instance.key.instance_id.as_str())
        .count();
    if rows.len() != expected {
        return Err(CHANGED.into());
    }
    Ok(rows)
}

/// `detail` is None when the host does not offer it, and null in the result
/// when it released or confirmed nothing.
fn public_row(
    row: &AssignedIncident,
    index: usize,
    expiry: jiff::Timestamp,
    detail: Option<Option<&AssignedIncidentDetail>>,
) -> serde_json::Value {
    // The local source letter is meaningful only on this one-host view.
    // Never publish the authority commitment as a correlation identifier.
    let mut view = json!({
        "source": "A", "index": index,
        "rule": row.rule, "advice": row.advice, "expires_at":expiry,
        "assignment_revision": row.assignment_revision,
    });
    if let Some(detail) = detail {
        view["detail"] = json!(detail.map(public_detail));
    }
    view
}

/// Neither the position nor a digest of the evidence. A plan, second opinions
/// and stored work appear only when the host sent them, and the free texts of
/// the other assistant stay out.
fn public_detail(detail: &AssignedIncidentDetail) -> serde_json::Value {
    let references = |rows: &[AssignedReference]| -> Vec<serde_json::Value> {
        rows.iter()
            .map(|row| {
                json!({
                    "source": row.reference.source, "observed_unix": row.reference.observed_unix,
                    "incomplete": row.reference.incomplete, "stale": row.stale,
                })
            })
            .collect()
    };
    let mut view = json!({
        "observed_unix": detail.observed_unix, "candidate": detail.candidate,
        "coverage": detail.coverage, "prior": detail.prior,
        "evidence": {
            "supporting": references(&detail.evidence.supporting),
            "contradicting": references(&detail.evidence.contradicting),
            "answers_withheld": detail.evidence.answers_withheld,
        },
    });
    if let Some(plan) = &detail.containment {
        // Explicit nulls, so an unknown value is not read as an empty one.
        let known = plan.class.is_some() || !plan.protected.is_empty();
        view["containment"] = json!({
            "class": plan.class, "protected": known.then_some(&plan.protected),
            "tasks": plan.impact.tasks, "dimensions": plan.dimensions,
            "steps": plan.steps, "deadline_unix": plan.deadline_unix,
        });
    }
    if !detail.reviews.is_empty() {
        let rows: Vec<_> = detail
            .reviews
            .iter()
            .map(|review| {
                json!({
                    "author": review.author, "outcome": review.outcome,
                    "reading": review.reading, "conclusion_included": review.conclusion_included,
                    "stale": review.stale, "created_unix": review.created_unix,
                })
            })
            .collect();
        view["reviews"] = json!(rows);
    }
    if let Some(work) = &detail.work {
        view["work"] = public_work(work);
    }
    view
}

/// The stored work without the digests of its evidence. An absent part keeps
/// its own state.
fn public_work(work: &AssignedWork) -> serde_json::Value {
    let public = |reference: &EvidenceRef| {
        json!({
            "source": reference.source, "observed_unix": reference.observed_unix,
            "incomplete": reference.incomplete,
        })
    };
    let evidence = match &work.evidence {
        AssignedPreserved::Stored { rows, omitted } => {
            let rows: Vec<_> = rows.iter().map(public).collect();
            json!({"state": "stored", "rows": rows, "omitted": omitted})
        }
        state @ (AssignedPreserved::NotGranted
        | AssignedPreserved::Unreadable
        | AssignedPreserved::NoneStored) => json!(state),
    };
    let analysis = match &work.analysis {
        AssignedAnalysis::Finished {
            succeeded,
            reference,
        } => json!({
            "state": "finished", "succeeded": succeeded,
            "reference": reference.as_ref().map(public),
        }),
        state @ (AssignedAnalysis::NotGranted
        | AssignedAnalysis::Unreadable
        | AssignedAnalysis::NoneStored
        | AssignedAnalysis::Reserved
        | AssignedAnalysis::Submitted) => json!(state),
    };
    json!({
        "assessment": work.assessment, "links": work.links, "checks": work.checks,
        "evidence": evidence, "analysis": analysis, "recovery": work.recovery,
    })
}

impl Chat {
    pub(super) async fn assigned(&self) -> Result<Report, String> {
        let target = self.require(Capability::Discover)?;
        let review = selection_review(target)?;
        self.verify().await?;
        let reader = self.client.open_dod_reader().map_err(|_| UNAVAILABLE)?;
        let first = reader.read_assignments().await.map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let expected = digest(&current(target, &first)?)?;
        let route = if let Some(owner) = self.source.rollover().await.map_err(|_| UNAVAILABLE)? {
            let cancel = harw_session_remote::ConnectCancellation::new();
            Some(
                owner
                    .external_route(
                        tokio::time::Instant::now() + Duration::from_secs(3),
                        &cancel,
                    )
                    .await
                    .map_err(|_| UNAVAILABLE)?,
            )
        } else {
            None
        };
        let latest = self
            .client
            .presentation(&target.instance)
            .await
            .map_err(|_| CHANGED)?;
        if selection_review(&latest)? != review || latest.availability != target.availability {
            return Err(CHANGED.into());
        }
        self.verify().await?;
        let start = Instant::now();
        let mut visit = reader.read_assignments().await.map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let rows = current(target, &visit)?;
        if first.source != visit.source
            || visit.as_of_unix < first.as_of_unix
            || expected != digest(&rows)?
            || expected != digest(&current(target, &first)?)?
            || route.as_ref().is_some_and(|owner| owner.is_retired())
        {
            return Err(CHANGED.into());
        }
        let count = rows.len();
        let mut report = self.report(
            self.label("personal.assigned", "DoD guidance · Assigned to this UIA"),
            json!({}),
        )?;
        let mut output = Vec::with_capacity(count);
        if rows.is_empty() {
            report.view.rows.push(
                self.label(
                    "personal.assigned_empty",
                    "No current guidance visible for this UIA.",
                )
                .into(),
            );
        }
        for (i, row) in rows.into_iter().enumerate() {
            let expiry = jiff::Timestamp::from_second(row.expires_unix).map_err(|_| CHANGED)?;
            let index = i + 1;
            let advice = match row.advice {
                AssignmentAdvice::MonitorOnly => {
                    self.label("personal.assigned_watch", "Monitor only")
                }
                AssignmentAdvice::ReviewCoverage => {
                    self.label("personal.assigned_coverage", "Review coverage")
                }
                AssignmentAdvice::InspectControls => {
                    self.label("personal.assigned_controls", "Inspect controls")
                }
                AssignmentAdvice::AwaitingOwner => {
                    self.label("personal.assigned_owner", "Awaiting operator")
                }
            };
            report.view.rows.push(format!("{}  ·  {advice}", row.rule));
            report.view.rows.push(self.translated(
                "personal.assigned_source",
                "Source {source} · Guidance {index} · Expires {expiry}",
                &[
                    ("source", "A"),
                    ("index", &index.to_string()),
                    ("expiry", &expiry.to_string()),
                ],
            ));
            let detail = visit
                .assignment_details_supported
                .then(|| visit.assignment_detail(row));
            if let Some(detail) = detail {
                report.view.rows.extend(detail_lines(self.language, detail));
            }
            output.push(public_row(row, index, expiry, detail));
        }
        report.view.options.extend(self.defense_row());
        if count > 0 {
            report.view.options.extend(self.defense_findings_row());
        }
        report.json["data"] = json!({
            "current_guidance": output, "observed_unix": visit.as_of_unix, "read_only": true,
        });
        report.view.status = self
            .label(
                "personal.assigned_hint",
                "Read only · Decisions remain in the operator inbox. Ctrl+D refreshes.",
            )
            .into();
        let stop = start + Duration::from_secs(20);
        report.view.valid_until = Some(report.view.valid_until.map_or(stop, |end| end.min(stop)));
        // Keep only this UIA's filtered rows under the live SDK visit. Dropping
        // the reader retires that visit, so ownership follows this one frame.
        visit.inbox = None;
        visit
            .assignments
            .retain(|row| row.assistant_instance == target.instance.key.instance_id.as_str());
        visit
            .assignment_details
            .retain(|detail| visit.assignments.iter().any(|row| detail.describes(row)));
        let pinned = Arc::clone(&self.source);
        report.view.current_visit = Some(Box::new(move || {
            let _retained = &reader;
            !visit.visit_retired()
                && route.as_ref().is_none_or(|r| !r.is_retired())
                && visit.current_assignments().count() == count
                && pinned.verify().is_ok()
        }));
        if report.view.expired() {
            return Err(CHANGED.into());
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::row;
    use super::*;

    fn item(instance: &str) -> AssignedIncident {
        AssignedIncident {
            finding_id: "private-finding".into(),
            record_digest: "private-digest".into(),
            rule: "owner.rule".into(),
            assistant_instance: instance.into(),
            assistant_name: "Sol".into(),
            source: "private-source".into(),
            coordinator_epoch: 1,
            sentinel: "private-sentinel".into(),
            sequence: 91,
            assignment_revision: 10,
            grant_revision: 11,
            expires_unix: 1_900_000_000,
            advice: AssignmentAdvice::MonitorOnly,
            ticket: None,
        }
    }

    #[test]
    fn exact_instance_and_epoch_bind_a_single_authorized_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = row("one")?;
        let mut rows = vec![item("two"), item("one")];
        assert_eq!(selected(&target, rows.iter())?, vec![&rows[1]]);
        rows[1].assistant_name = "renamed".into();
        assert!(selected(&target, rows.iter()).is_err());
        rows[1] = item("one");
        rows[1].coordinator_epoch += 1;
        assert!(selected(&target, rows.iter()).is_err());
        rows[1] = item("one");
        rows.push(item("one"));
        assert!(selected(&target, rows.iter()).is_err());
        rows[2].sequence += 1;
        rows[2].source = "different".into();
        assert!(selected(&target, rows.iter()).is_err());
        Ok(())
    }

    #[test]
    fn operator_projection_never_exports_private_associations()
    -> Result<(), Box<dyn std::error::Error>> {
        let item = item("private-instance");
        let expiry = jiff::Timestamp::from_second(item.expires_unix)?;
        let output = public_row(&item, 1, expiry, None);
        assert_eq!(output["source"], "A");
        assert_eq!(output["advice"], "monitor_only");
        assert!(!output.to_string().contains("private-"));
        assert!(output.get("ticket").is_none());
        assert!(output.get("grant_revision").is_none());
        // An older host, one without a confirmed detail and a detail differ.
        assert!(output.get("detail").is_none());
        let output = public_row(&item, 1, expiry, Some(None));
        assert!(output["detail"].is_null() && output.get("detail").is_some());

        let digest = harw_types::ContentDigest::of(b"observation").to_string();
        let mut detail: AssignedIncidentDetail = serde_json::from_value(json!({
            "incident": {"instance": item.sentinel, "sequence": item.sequence},
            "observed_unix": 1_800_000_000,
            "candidate": {"state": "none_stored"},
            "evidence": {
                "supporting": [{"stale": true, "reference": {
                    "source": "triage_verdict", "digest": digest, "incomplete": false,
                }}],
                "answers_withheld": true,
            },
            "prior": {"state": "not_granted"},
        }))?;
        let output = public_row(&item, 1, expiry, Some(Some(&detail)));
        let row = &output["detail"]["evidence"]["supporting"][0];
        assert_eq!(row["source"], "triage_verdict");
        assert_eq!(row["stale"], true);
        // A source without a time stays unknown.
        assert!(row["observed_unix"].is_null());
        assert_eq!(output["detail"]["evidence"]["answers_withheld"], true);
        // An older host sends neither a plan nor a second opinion.
        assert!(output["detail"].get("containment").is_none());
        assert!(output["detail"].get("reviews").is_none());
        assert!(output["detail"].get("work").is_none());
        let text = output.to_string();
        for hidden in ["private-", &digest, "sequence", "instance"] {
            assert!(!text.contains(hidden), "{hidden}");
        }

        detail.containment = Some(serde_json::from_value(json!({
            "dimensions": [], "steps": [], "deadline_unix": 1_800_000_100,
        }))?);
        detail.reviews = vec![serde_json::from_value(json!({
            "author": "second-01", "outcome": "disagrees", "reading": "not_harmful",
            "findings": ["free model text"], "missing_evidence": ["free model text"],
            "limitations": ["free model text"], "conclusion_included": true, "stale": false,
            "created_unix": 1_799_999_000,
        }))?];
        detail.work = Some(serde_json::from_value(json!({
            "assessment": {"state": "not_granted"},
            "links": {"state": "none_observed"},
            "checks": {"state": "unreadable"},
            "evidence": {"state": "stored", "omitted": 1, "rows": [{
                "source": "preserved_snapshot", "digest": digest, "incomplete": true,
            }]},
            "analysis": {"state": "finished", "succeeded": false, "reference": {
                "source": "isolated_analysis", "digest": digest,
                "observed_unix": 1_799_999_500, "incomplete": false,
            }},
            "recovery": {
                "state": "planned", "revision": 1, "steps": 3, "done": 0, "blockers": 0,
            },
        }))?);
        let output = public_row(&item, 1, expiry, Some(Some(&detail)));
        let plan = &output["detail"]["containment"];
        for unknown in ["class", "protected", "tasks"] {
            assert!(
                plan.get(unknown).is_some_and(|value| value.is_null()),
                "{unknown}"
            );
        }
        assert_eq!(
            output["detail"]["reviews"],
            json!([{
                "author": "second-01", "outcome": "disagrees", "reading": "not_harmful",
                "conclusion_included": true, "stale": false, "created_unix": 1_799_999_000,
            }])
        );
        assert_eq!(
            output["detail"]["work"],
            json!({
                "assessment": {"state": "not_granted"},
                "links": {"state": "none_observed"},
                "checks": {"state": "unreadable"},
                "evidence": {"state": "stored", "omitted": 1, "rows": [{
                    "source": "preserved_snapshot", "observed_unix": null, "incomplete": true,
                }]},
                "analysis": {"state": "finished", "succeeded": false, "reference": {
                    "source": "isolated_analysis", "observed_unix": 1_799_999_500,
                    "incomplete": false,
                }},
                "recovery": {
                    "state": "planned", "revision": 1, "steps": 3, "done": 0, "blockers": 0,
                },
            })
        );
        let text = output.to_string();
        for hidden in [
            "private-",
            &digest,
            "sequence",
            "instance",
            "free model text",
        ] {
            assert!(!text.contains(hidden), "{hidden}");
        }
        Ok(())
    }
}
