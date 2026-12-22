//! Reviewed limits of an assignment over several rules. The covered rules
//! are fixed when the owner confirms, a later class table can only narrow
//! them. Mandatory alerts and human tickets never consult these terms.

use harw_ops::dod_assignment::{DodFinding, class_rules, covered_rules, valid_rule};
use harw_protocol::uia::{
    AssistantDefensePolicy, AssistantDefenseProcessor, AssistantDefenseScope,
};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use super::{Result, denied};

const MAX_COVERED: usize = 64;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::personal_uia_defense) struct Terms {
    pub scope: AssistantDefenseScope,
    /// Rules at the time of the confirmation, sorted and distinct.
    pub covered: Vec<String>,
    pub policy: AssistantDefensePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<AssistantDefenseProcessor>,
}

impl Terms {
    pub fn new(scope: AssistantDefenseScope, policy: AssistantDefensePolicy) -> Result<Self> {
        let covered = covered_rules(&scope.rules, &scope.classes)
            .ok_or_else(|| denied("Unbekannte Regelklasse oder ungültige Regel."))?;
        if policy
            .contact
            .quiet
            .as_ref()
            .is_some_and(|quiet| TimeZone::get(&quiet.time_zone).is_err())
        {
            return Err(denied("Unbekannte IANA-Zeitzone."));
        }
        let terms = Self {
            scope,
            covered,
            policy,
            processor: None,
        };
        if !terms.valid() {
            return Err(denied(
                "Regeln, Sensoren oder Grenzen liegen außerhalb des erlaubten Bereichs.",
            ));
        }
        Ok(terms)
    }

    /// Leaves out the time zone database, so that a host without this zone
    /// can still read and end the assignment.
    pub fn valid(&self) -> bool {
        self.scope.valid()
            && self.policy.valid()
            && self
                .processor
                .as_ref()
                .is_none_or(|processor| processor.valid() && self.policy.max_tokens > 0)
            && (1..=MAX_COVERED).contains(&self.covered.len())
            && self.covered.iter().all(|rule| valid_rule(rule))
            && self.covered.windows(2).all(|pair| pair[0] < pair[1])
            && self
                .scope
                .rules
                .iter()
                .all(|rule| self.covered.contains(rule))
    }

    pub fn covers_rule(&self, rule: &str) -> bool {
        self.covered.iter().any(|row| row == rule)
            && (self.scope.rules.iter().any(|row| row == rule)
                || self
                    .scope
                    .classes
                    .iter()
                    .any(|class| class_rules(class).is_some_and(|rules| rules.contains(&rule))))
    }

    /// An unknown sensor is outside of a selection of sources.
    pub fn covers(&self, finding: &DodFinding<'_>) -> bool {
        self.covers_rule(finding.rule)
            && (self.scope.sources.is_empty()
                || finding
                    .sensor
                    .is_some_and(|sensor| self.scope.sources.iter().any(|row| row == sensor)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Duty, State, fixture};
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn an_earlier_file_keeps_its_bytes_and_its_single_rule() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let source = fixture::source()?;
        let old = format!(
            concat!(
                r#"{{"version":1,"revision":2,"assignment":{{"principal":{{"assistant":{},"#,
                r#""catalog":"{}","device":{},"membership":"{}","rule":"exec"}},"source":{},"#,
                r#""revision":1,"expires_unix":100,"grant":{{"revision":2,"expires_unix":90,"#,
                r#""orient":true,"recommend":false,"analyze":false,"recover":false,"learn":false}},"#,
                r#""decisions":[],"execution":null}}}}"#
            ),
            serde_json::to_string(&principal.assistant)?,
            principal.catalog,
            serde_json::to_string(&principal.device)?,
            principal.membership,
            serde_json::to_string(&source)?,
        );
        let state: State = serde_json::from_str(&old)?;
        state.validate(&principal.slot()?)?;
        let assignment = state.current(&principal)?;
        assert!(assignment.terms.is_none() && assignment.covered() == ["exec"]);
        let grant = assignment.grant.as_ref().ok_or("grant")?;
        assert!(grant.all() == [Duty::Orient]);
        assert!(assignment.covers(&DodFinding {
            rule: "exec",
            sensor: None
        }));
        assert!(!assignment.covers_rule("egress-flow"));
        assert_eq!(serde_json::to_string(&state)?, old);
        assert_eq!(
            principal.slot()?,
            super::super::Principal::slot_for(&principal.assistant.key.scope, "exec")?
        );
        Ok(())
    }

    #[test]
    fn classes_are_resolved_once_and_later_tables_only_narrow() -> TestResult {
        let mut terms = fixture::terms(&["custom"], &["egress", "baseline"])?;
        assert_eq!(
            terms.covered,
            ["baseline-deviation", "custom", "egress-flow", "listener-new"]
        );
        assert!(fixture::terms(&["custom"], &["everything"]).is_err());

        // A rule that left the table is lost, a rule that joined it is not won.
        terms.covered = vec!["custom".into(), "egress-flow".into(), "retired".into()];
        assert!(terms.valid());
        assert!(terms.covers_rule("custom") && terms.covers_rule("egress-flow"));
        assert!(!terms.covers_rule("retired") && !terms.covers_rule("listener-new"));
        terms.covered.swap(0, 1);
        assert!(!terms.valid());
        Ok(())
    }

    #[test]
    fn a_selected_source_excludes_an_unknown_sensor() -> TestResult {
        let mut terms = fixture::terms(&["egress-flow"], &[])?;
        let finding = |sensor| DodFinding {
            rule: "egress-flow",
            sensor,
        };
        assert!(terms.covers(&finding(None)) && terms.covers(&finding(Some("journal"))));
        terms.scope.sources = vec!["flows".into()];
        assert!(terms.covers(&finding(Some("flows"))));
        assert!(!terms.covers(&finding(Some("journal"))) && !terms.covers(&finding(None)));
        Ok(())
    }

    #[test]
    fn new_limits_need_a_known_zone_and_a_processor_needs_tokens() -> TestResult {
        use harw_protocol::uia::AssistantQuietHours;
        let scope = fixture::terms(&["exec"], &[])?.scope;
        let mut policy = fixture::policy();
        policy.contact.quiet = Some(AssistantQuietHours {
            time_zone: "Nowhere/Unknown".into(),
            from_minute: 0,
            until_minute: 60,
        });
        assert!(Terms::new(scope, policy).is_err());

        let mut terms = fixture::terms(&["exec"], &[])?;
        terms.processor = Some(AssistantDefenseProcessor {
            route: "security".into(),
            model: "local model".into(),
            destination: "this host".into(),
            revision: std::num::NonZeroU64::MIN,
        });
        assert!(terms.valid());
        terms.policy.max_tokens = 0;
        assert!(!terms.valid());
        Ok(())
    }
}
