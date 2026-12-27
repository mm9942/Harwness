//! Grammatik der Modellverwaltung unter `harw model` (Abschnitt 4 von
//! `docs/planning/model-management/README.md`).
//!
//! [`ModelAdminAction`] wird mit `#[command(flatten)]` in
//! [`super::ModelsAction`] eingehängt; `list`, `add` und `remove` stehen dort.
//! Die Werte bleiben hier Text und werden erst bei der Verteilung
//! (`model_admin_cmd::run`) in ihre Typen übersetzt.

use clap::builder::NonEmptyStringValueParser;
use clap::{Subcommand, ValueHint};

/// Verwaltende Unterbefehle von `harw model`.
#[derive(Debug, Subcommand)]
pub enum ModelAdminAction {
    /// Zeigt Werte, Verwendungen und Status eines Modells.
    Info {
        /// `provider/modell`.
        #[arg(value_hint = ValueHint::Other)]
        target: String,
    },
    /// Setzt eigene Werte eines Modells; `auto` nimmt einen Wert zurück.
    Edit {
        /// `provider/modell`.
        #[arg(value_hint = ValueHint::Other)]
        target: String,
        /// Anzeigename.
        #[arg(long)]
        name: Option<String>,
        /// Alias, mehrfach angebbar.
        #[arg(long = "alias", value_name = "ALIAS", value_parser = NonEmptyStringValueParser::new())]
        aliases: Vec<String>,
        /// Kontextfenster in Tokens.
        #[arg(long, value_name = "TOKENS")]
        context: Option<String>,
        /// Ausgabegrenze in Tokens.
        #[arg(long, value_name = "TOKENS")]
        max_output: Option<String>,
        /// Bild-Eingabe.
        #[arg(long, value_parser = ["yes", "no", "auto"])]
        image: Option<String>,
        /// Werkzeugaufrufe.
        #[arg(long, value_parser = ["yes", "no", "auto"])]
        tools: Option<String>,
        /// Denken.
        #[arg(long, value_parser = ["yes", "no", "auto"])]
        reasoning: Option<String>,
        /// Denkstufe (`minimal` bis `max`) oder `auto`.
        #[arg(long, value_name = "LEVEL")]
        effort: Option<String>,
    },
    /// Blendet Modelle eines Anbieters aus.
    Hide {
        /// `provider/modell`, mehrere vom selben Anbieter.
        #[arg(required = true, value_hint = ValueHint::Other)]
        targets: Vec<String>,
    },
    /// Zeigt ausgeblendete Modelle wieder.
    Unhide {
        /// `provider/modell`, mehrere vom selben Anbieter.
        #[arg(required = true, value_hint = ValueHint::Other)]
        targets: Vec<String>,
    },
    /// Nimmt die Markierung „neu“ zurück.
    Seen {
        #[arg(value_hint = ValueHint::Other)]
        provider: String,
        /// Modell-IDs; ohne Angabe alle neuen.
        #[arg(value_hint = ValueHint::Other, value_parser = NonEmptyStringValueParser::new())]
        models: Vec<String>,
    },
    /// Setzt, welche Modelle eines Anbieters sichtbar sind.
    Visibility {
        #[arg(value_hint = ValueHint::Other)]
        provider: String,
        /// `all`, `only` oder `except`.
        #[arg(value_parser = ["all", "only", "except"])]
        rule: String,
        /// Modell-IDs; bei `only` und `except` mindestens eine.
        #[arg(
            value_hint = ValueHint::Other,
            value_parser = NonEmptyStringValueParser::new(),
            required_if_eq_any([("rule", "only"), ("rule", "except")])
        )]
        models: Vec<String>,
    },
    /// Markiert ein Modell als Favorit.
    Favorite {
        /// `provider/modell`.
        #[arg(value_hint = ValueHint::Other)]
        target: String,
        /// Nimmt die Markierung zurück.
        #[arg(long)]
        off: bool,
    },
    /// Stellt ein Modell an einen Platz der Reihenfolge.
    Move {
        /// `provider/modell`.
        #[arg(value_hint = ValueHint::Other)]
        target: String,
        /// Platz, ab 1 gezählt.
        #[arg(value_parser = place_number)]
        place: usize,
    },
    /// Sendet eine kurze Testanfrage (kann Geld kosten).
    Test {
        /// `provider` (mit gemerktem Testmodell) oder `provider/modell`.
        #[arg(value_hint = ValueHint::Other)]
        target: String,
        /// Merkt das Modell nach gelungenem Test als Testmodell.
        #[arg(long)]
        set_default: bool,
    },
    /// Zusammenstellungen der Rollenmodelle verwalten.
    Preset {
        #[command(subcommand)]
        action: ModelPresetAction,
    },
}

/// Aktionen von `harw model preset`.
#[derive(Debug, Subcommand)]
pub enum ModelPresetAction {
    /// Listet die Zusammenstellungen auf.
    List,
    /// Zeigt die Wirkung je Rolle, ohne etwas zu ändern.
    Show {
        #[arg(value_hint = ValueHint::Other)]
        name: String,
    },
    /// Schaltet auf eine Zusammenstellung um.
    Use {
        #[arg(value_hint = ValueHint::Other)]
        name: String,
    },
    /// Löscht eine Zusammenstellung.
    Delete {
        #[arg(value_hint = ValueHint::Other)]
        name: String,
    },
    /// Speichert die aktuelle Rollenwahl als Zusammenstellung.
    Save {
        #[arg(value_hint = ValueHint::Other)]
        name: String,
        /// Bezeichnung für die Anzeige.
        #[arg(long)]
        label: Option<String>,
    },
}

/// Ein Platz der Reihenfolge; gezählt wird ab 1.
fn place_number(input: &str) -> Result<usize, String> {
    match input.parse::<usize>() {
        Ok(place) if place > 0 => Ok(place),
        Ok(_) | Err(_) => Err(format!("Der Platz ist eine Zahl ab 1: {input:?}")),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{ModelAdminAction, ModelPresetAction};
    use crate::test_support::{TestError, TestResult, ctx};

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: ModelAdminAction,
    }

    fn parse(args: &[&str]) -> Result<ModelAdminAction, clap::Error> {
        TestCli::try_parse_from(std::iter::once("model").chain(args.iter().copied()))
            .map(|cli| cli.action)
    }

    fn action(args: &[&str]) -> TestResult<ModelAdminAction> {
        parse(args).map_err(ctx("Aufruf sollte parsen"))
    }

    #[test]
    fn every_command_of_the_table_parses() -> TestResult {
        for args in [
            &["info", "a/m"][..],
            &["edit", "a/m"],
            &[
                "edit",
                "a/m",
                "--name",
                "N",
                "--alias",
                "x",
                "--context",
                "auto",
                "--max-output",
                "10",
                "--image",
                "yes",
                "--tools",
                "no",
                "--reasoning",
                "auto",
                "--effort",
                "high",
            ],
            &["hide", "a/m", "a/n"],
            &["unhide", "a/m", "a/n"],
            &["seen", "a"],
            &["seen", "a", "m", "n"],
            &["visibility", "a", "all"],
            &["visibility", "a", "only", "m"],
            &["visibility", "a", "except", "m", "n"],
            &["favorite", "a/m"],
            &["move", "a/m", "2"],
            &["test", "a"],
            &["test", "a/m", "--set-default"],
            &["preset", "list"],
            &["preset", "show", "p"],
            &["preset", "use", "p"],
            &["preset", "delete", "p"],
            &["preset", "save", "p"],
            &["preset", "save", "p", "--label", "L"],
        ] {
            action(args)?;
        }
        Ok(())
    }

    #[test]
    fn off_and_label_arrive() -> TestResult {
        let ModelAdminAction::Favorite { off, .. } = action(&["favorite", "a/m", "--off"])? else {
            return Err(TestError::Unexpected("erwartete Favorite".into()));
        };
        assert!(off);
        let ModelAdminAction::Preset {
            action: ModelPresetAction::Save { name, label },
        } = action(&["preset", "save", "p", "--label", "L"])?
        else {
            return Err(TestError::Unexpected("erwartete Preset Save".into()));
        };
        assert_eq!((name.as_str(), label.as_deref()), ("p", Some("L")));
        Ok(())
    }

    #[test]
    fn wrong_places_and_empty_lists_are_refused() {
        for args in [
            &["move", "a/m", "0"][..],
            &["move", "a/m", "-1"],
            &["move", "a/m", "erster"],
            &["move", "a/m"],
            &["visibility", "a", "only"],
            &["visibility", "a", "except"],
            &["visibility", "a", "only", ""],
            &["visibility", "a", "none"],
            &["hide"],
            &["unhide"],
            &["edit", "a/m", "--image", "ja"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
