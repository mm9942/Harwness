//! Learning, retention and review of private spaces. The host counts what a
//! change removes. Only the change it previewed can be applied.
use super::*;
use harw_protocol::uia::{
    AssistantMemoryLearning as Learning, AssistantMemorySettingsResult as SettingsView,
    AssistantMemorySpaceSettings as Rules,
};
use harw_web::assistant::MemoryLearning;

fn learning_name(learning: Learning) -> &'static str {
    match learning {
        Learning::Off => "lernt nichts",
        Learning::Manual => "Vorschläge warten auf dich",
        Learning::ApprovedAutomatic => "übernimmt Vorschläge ohne Nachfrage",
    }
}

fn days(count: u16) -> String {
    match count {
        1 => "1 Tag".into(),
        count => format!("{count} Tage"),
    }
}

/// All three values in words.
fn terms(rules: &Rules) -> String {
    format!(
        "Lernen: {} · Aufbewahrung: {} · Erinnerung zur Prüfung: {}",
        learning_name(rules.learning),
        rules
            .retain_days
            .map_or_else(|| "bis du löschst".to_owned(), days),
        rules
            .review_days
            .map_or_else(|| "aus".to_owned(), |count| format!("nach {}", days(count)))
    )
}

impl Visit {
    pub(super) fn settings_projection(
        &mut self,
        read: Read,
        result: SettingsView,
    ) -> Result<Value> {
        let (Read::Settings, SettingsView::List { rows }) = (read, result) else {
            return Err(Failure::Changed);
        };
        let rows = rows
            .into_iter()
            .map(|row| {
                let mut value = json!({"space":row.space,"shared":row.shared,
                    "learning":row.settings.learning,"retain_days":row.settings.retain_days,
                    "review_days":row.settings.review_days,"revision":row.revision.to_string(),
                    "review_due":row.review_due,"review":row.review});
                value["handle"] = json!(self.index(Target::Settings(row))?);
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        let access = self.access.unwrap_or_default();
        Ok(json!({"status":"space_settings","can_change":access.select,
            "can_shorten":access.forget,"rows":rows}))
    }

    /// The settings are a host preview first. Only its saved change with the
    /// proof is applied.
    pub(super) fn settings_change(&self, change: &Change) -> Result<(Memory, String)> {
        let Change::ConfigureSpace {
            handle,
            learning,
            retain_days,
            review_days,
        } = change
        else {
            return Err(Failure::Review);
        };
        let access = self.access.ok_or(Failure::Review)?;
        let Target::Settings(row) = self.target(handle).map_err(|_| Failure::Review)? else {
            return Err(Failure::Review);
        };
        // The review shows the summary of the host's preview instead.
        let summary = format!("Einstellungen des Gedächtnisses {}", row.space);
        if let Some(offer) = &self.settings_offer {
            return Ok((offer.clone(), summary));
        }
        let rules = Rules {
            learning: match learning {
                MemoryLearning::Off => Learning::Off,
                MemoryLearning::Manual => Learning::Manual,
                MemoryLearning::ApprovedAutomatic => Learning::ApprovedAutomatic,
            },
            retain_days: *retain_days,
            review_days: *review_days,
        };
        // The host refuses each of these as well.
        if !access.select
            || !rules.valid()
            || rules == row.settings
            || rules.shortens(&row.settings) && !access.forget
        {
            return Err(Failure::Review);
        }
        Ok((
            Memory::Settings {
                action: Settings::Preview {
                    space: row.space.clone(),
                    expected: row.revision,
                    settings: rules,
                },
            },
            summary,
        ))
    }

    /// Keeps the previewed change with its proof in this visit, like
    /// `share_effect`.
    pub(super) fn settings_effect(&mut self, result: Facts) -> Result<(Value, String)> {
        let Facts::Settings { result } = result else {
            return Err(Failure::Review);
        };
        let SettingsView::Preview {
            space,
            settings,
            revision,
            removes,
            proof,
        } = *result
        else {
            return Err(Failure::Review);
        };
        let removal = match removes {
            0 => "entfernt keinen Eintrag".to_owned(),
            1 => "entfernt 1 Eintrag".to_owned(),
            count => format!("entfernt {count} Einträge, auch daraus abgeleitete"),
        };
        let summary = format!("Gedächtnis {space} · {} · {removal}", terms(&settings));
        let effect = json!({"space":space,"learning":settings.learning,
            "retain_days":settings.retain_days,"review_days":settings.review_days,
            "revision":revision.to_string(),"removes":removes});
        self.settings_offer = Some(Memory::Settings {
            action: Settings::Configure {
                space,
                expected: revision,
                settings,
                proof,
            },
        });
        Ok((effect, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantMemorySettingsRow as Row;
    use harw_types::ContentDigest;

    /// A space that keeps its records for 90 days.
    fn listing(access: Access) -> Result<(Visit, String)> {
        let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
        visit.shared = true;
        visit.access = Some(access);
        let page = visit.settings_projection(
            Read::Settings,
            SettingsView::List {
                rows: vec![Row {
                    space: "house".into(),
                    shared: false,
                    settings: Rules {
                        retain_days: Some(90),
                        ..Rules::default()
                    },
                    revision: u64::MAX - 2,
                    review_due: 0,
                    review: vec![],
                }],
            },
        )?;
        assert_eq!(page["can_change"], access.select);
        assert_eq!(page["can_shorten"], access.forget);
        assert_eq!(page["rows"][0]["revision"], (u64::MAX - 2).to_string());
        assert!(page["rows"][0]["review_days"].is_null());
        let handle = page["rows"][0]["handle"].as_str().ok_or(Failure::Page)?;
        let handle = handle.to_owned();
        Ok((visit, handle))
    }

    fn configure(handle: &str, retain_days: Option<u16>) -> Change {
        Change::ConfigureSpace {
            handle: handle.into(),
            learning: MemoryLearning::Off,
            retain_days,
            review_days: None,
        }
    }

    fn owner(forget: bool) -> Access {
        Access {
            select: true,
            forget,
            ..Access::default()
        }
    }

    #[test]
    fn a_change_is_only_a_preview_and_an_earlier_end_needs_the_right_to_delete() -> Result<()> {
        let (visit, handle) = listing(owner(false))?;
        let change = visit.settings_change(&configure(&handle, None));
        assert!(matches!(
            change,
            Ok((action @ Memory::Settings { action: Settings::Preview { .. } }, _))
                if !action.writes()
        ));
        for refused in [Some(30), Some(90), Some(0), Some(3651)] {
            assert!(visit.settings_change(&configure(&handle, refused)).is_err());
        }
        assert!(visit.settings_change(&configure("other", None)).is_err());

        let (visit, handle) = listing(owner(true))?;
        assert!(visit.settings_change(&configure(&handle, Some(30))).is_ok());
        let (visit, handle) = listing(Access {
            forget: true,
            ..Access::default()
        })?;
        assert!(visit.settings_change(&configure(&handle, None)).is_err());
        Ok(())
    }

    #[test]
    fn only_the_previewed_settings_are_applied_and_their_proof_stays_here() -> Result<()> {
        let (mut visit, handle) = listing(owner(true))?;
        let change = configure(&handle, Some(30));
        let settings = Rules {
            retain_days: Some(30),
            ..Rules::default()
        };
        let proof = ContentDigest::of(b"proof");
        let changed = Facts::Changed {
            revision: 1,
            replay: false,
        };
        assert!(visit.settings_effect(changed).is_err());
        assert!(visit.settings_offer.is_none());
        let (effect, summary) = visit.settings_effect(Facts::Settings {
            result: Box::new(SettingsView::Preview {
                space: "house".into(),
                settings,
                revision: u64::MAX - 2,
                removes: 4,
                proof,
            }),
        })?;
        assert_eq!(effect["removes"], 4);
        assert_eq!(effect["revision"], (u64::MAX - 2).to_string());
        assert!(!effect.to_string().contains(&proof.to_string()));
        for part in ["house", "lernt nichts", "30 Tage", "aus", "4 Einträge"] {
            assert!(summary.contains(part));
        }
        let expected = Memory::Settings {
            action: Settings::Configure {
                space: "house".into(),
                expected: u64::MAX - 2,
                settings,
                proof,
            },
        };
        assert!(matches!(visit.settings_change(&change), Ok((action, _)) if action == expected));
        Ok(())
    }

    #[test]
    fn settings_continue_only_a_visit_that_knows_them() -> Result<()> {
        let (mut visit, _) = listing(owner(true))?;
        assert!(matches!(
            visit.read(Op::SpaceSettings {}),
            Ok(Read::Settings)
        ));
        visit.shared = false;
        assert!(visit.read(Op::SpaceSettings {}).is_err());
        Ok(())
    }
}
