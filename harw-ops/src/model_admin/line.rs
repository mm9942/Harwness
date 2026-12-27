//! Eine [`ModelChange`] als Eingabe hinter `/models manage `.
//!
//! Gegenstück zum Lesen in `models.rs`, für Oberflächen, die nur Slash-Zeilen
//! senden. Lässt sich ein Wert in dieser Grammatik nicht ausdrücken, entsteht
//! `None`, nie eine andere Änderung. Anbieternamen werden so geschrieben, wie
//! sie dastehen; gemeint ist der kanonische Name aus der Übersicht.

use std::collections::BTreeSet;

use harw_config::{ModelField, ModelRef};

use super::types::{ModelChange, OwnValues, VisibilityRule};

/// Die Eingabe hinter `/models manage `, ohne diesen Vorsatz und ohne
/// `--confirm`. `None` für [`ModelChange::Scan`] und für nicht ausdrückbare
/// Werte.
#[must_use]
pub fn manage_line(change: &ModelChange) -> Option<String> {
    let words = match change {
        ModelChange::Add { target, values } => {
            let mut words = vec!["add".to_owned(), target_word(target)?];
            value_words(&mut words, values, &BTreeSet::new())?;
            words
        }
        ModelChange::Edit {
            target,
            values,
            reset,
        } => {
            let mut words = vec!["edit".to_owned(), target_word(target)?];
            value_words(&mut words, values, reset)?;
            words
        }
        ModelChange::Remove {
            target,
            replacement,
        } => {
            let mut words = vec!["remove".to_owned(), target_word(target)?];
            replacement_words(&mut words, replacement.as_ref())?;
            words
        }
        ModelChange::Show { provider, models } => {
            let mut words = vec!["show".to_owned()];
            target_words(&mut words, provider, models)?;
            words
        }
        ModelChange::Hide {
            provider,
            models,
            replacement,
        } => {
            let mut words = vec!["hide".to_owned()];
            target_words(&mut words, provider, models)?;
            replacement_words(&mut words, replacement.as_ref())?;
            words
        }
        ModelChange::MarkSeen { provider, models } => {
            let mut words = vec!["seen".to_owned(), provider_word(provider)?];
            id_words(&mut words, models)?;
            words
        }
        ModelChange::SetRule { provider, rule } => {
            let mut words = vec!["rule".to_owned(), provider_word(provider)?];
            let (kind, ids): (&str, &[String]) = match rule {
                VisibilityRule::All => ("all", &[]),
                VisibilityRule::Only(ids) if !ids.is_empty() => ("only", ids),
                VisibilityRule::Except(ids) if !ids.is_empty() => ("except", ids),
                VisibilityRule::Only(_) | VisibilityRule::Except(_) => return None,
            };
            words.push(kind.to_owned());
            id_words(&mut words, ids)?;
            words
        }
        ModelChange::Favorite { target, on } => vec![
            "favorite".to_owned(),
            target_word(target)?,
            if *on { "on" } else { "off" }.to_owned(),
        ],
        ModelChange::Move { target, position } => vec![
            "move".to_owned(),
            target_word(target)?,
            position.checked_add(1)?.to_string(),
        ],
        ModelChange::SetTestModel { target } => {
            vec!["test-model".to_owned(), target_word(target)?]
        }
        ModelChange::Scan { .. } => return None,
        ModelChange::SavePreset { name, label } => {
            let mut words = vec!["preset".to_owned(), "save".to_owned(), encode_text(name)?];
            if let Some(label) = label {
                words.push("--label".to_owned());
                words.push(encode_text(label)?);
            }
            words
        }
        ModelChange::UsePreset { name } => {
            vec!["preset".to_owned(), "use".to_owned(), encode_text(name)?]
        }
        ModelChange::DeletePreset { name } => {
            vec!["preset".to_owned(), "delete".to_owned(), encode_text(name)?]
        }
    };
    Some(words.join(" "))
}

/// Ob `word` unverändert als genau ein Token ankommt. Anführungszeichen und `\`
/// verbraucht schon die Eingabezeile des Terminals.
fn is_token(word: &str) -> bool {
    !word.is_empty()
        && !word.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '\'' | '"' | '\\')
        })
}

fn provider_word(provider: &str) -> Option<String> {
    (is_token(provider) && !provider.starts_with("--") && !provider.contains('/'))
        .then(|| provider.to_owned())
}

/// `provider/id`; gelesen wird am ersten `/` getrennt.
fn pair_word(provider: &str, id: &str) -> Option<String> {
    let provider = provider_word(provider)?;
    is_token(id).then(|| format!("{provider}/{id}"))
}

fn target_word(target: &ModelRef) -> Option<String> {
    pair_word(&target.provider, &target.id)
}

/// Mindestens ein Ziel, alle beim selben Anbieter.
fn target_words(words: &mut Vec<String>, provider: &str, models: &[String]) -> Option<()> {
    if models.is_empty() {
        return None;
    }
    for id in models {
        words.push(pair_word(provider, id)?);
    }
    Some(())
}

/// Modell-IDs, die wörtlich gelesen werden.
fn id_words(words: &mut Vec<String>, ids: &[String]) -> Option<()> {
    for id in ids {
        if !is_token(id) || id.starts_with("--") {
            return None;
        }
        words.push(id.clone());
    }
    Some(())
}

fn replacement_words(words: &mut Vec<String>, replacement: Option<&ModelRef>) -> Option<()> {
    if let Some(replacement) = replacement {
        words.push("--replace".to_owned());
        words.push(target_word(replacement)?);
    }
    Some(())
}

/// Die Flags von `add`/`edit`.
fn value_words(
    words: &mut Vec<String>,
    values: &OwnValues,
    reset: &BTreeSet<ModelField>,
) -> Option<()> {
    let OwnValues {
        name,
        aliases,
        context_window,
        max_tokens,
        image_input,
        tool_calling,
        reasoning,
        default_reasoning_effort,
    } = values;
    let mut set = BTreeSet::new();
    let mut push = |field: ModelField, value: String| {
        set.insert(field);
        words.push(flag(field).to_owned());
        words.push(value);
    };
    if let Some(name) = name {
        push(ModelField::Name, encode_text(name)?);
    }
    if let Some(aliases) = aliases {
        // Ohne `--alias` hieße die leere Liste „nicht ändern“.
        if aliases.is_empty() {
            return None;
        }
        for alias in aliases {
            push(ModelField::Aliases, encode_text(alias)?);
        }
    }
    for (field, number) in [
        (ModelField::ContextWindow, context_window),
        (ModelField::MaxTokens, max_tokens),
    ] {
        if let Some(number) = number {
            if *number == 0 {
                return None;
            }
            push(field, number.to_string());
        }
    }
    for (field, answer) in [
        (ModelField::ImageInput, image_input),
        (ModelField::ToolCalling, tool_calling),
        (ModelField::Reasoning, reasoning),
    ] {
        if let Some(answer) = answer {
            push(field, if *answer { "yes" } else { "no" }.to_owned());
        }
    }
    if let Some(effort) = default_reasoning_effort {
        push(ModelField::DefaultReasoningEffort, effort.to_string());
    }
    for field in reset {
        // Setzen und Zurücknehmen desselben Feldes lehnt das Lesen ab.
        if set.contains(field) {
            return None;
        }
        words.push(flag(*field).to_owned());
        words.push("auto".to_owned());
    }
    Some(())
}

fn flag(field: ModelField) -> &'static str {
    match field {
        ModelField::Name => "--name",
        ModelField::Aliases => "--alias",
        ModelField::ContextWindow => "--context",
        ModelField::MaxTokens => "--max-output",
        ModelField::ImageInput => "--image",
        ModelField::ToolCalling => "--tools",
        ModelField::Reasoning => "--reasoning",
        ModelField::DefaultReasoningEffort => "--effort",
    }
}

/// Prozentkodiert freien Text. `None`, wenn das Lesen ihn ablehnt: leer, nur
/// Leerraum oder mit Steuerzeichen. Ein führendes `-` und die Wörter `auto` und
/// `pick` werden kodiert, damit sie nicht als Flag, Zurücknehmen oder für ferne
/// Geräte gesperrtes Wort gelten.
fn encode_text(text: &str) -> Option<String> {
    if text.trim().is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let mut encoded = String::with_capacity(text.len());
    for (index, byte) in text.bytes().enumerate() {
        let plain = byte.is_ascii_alphanumeric()
            || matches!(byte, b'.' | b'_')
            || (byte == b'-' && index > 0);
        if plain && !(index == 0 && matches!(text, "auto" | "pick")) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(encoded)
}
