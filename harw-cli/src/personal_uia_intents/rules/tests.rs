//! The fixed phrases in all four languages, and everything that must not count
//! as one.

use jiff::{civil::date, tz::TimeZone};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// A Tuesday, 10:00 in Berlin.
fn now() -> TestResult<Zoned> {
    Ok(date(2026, 1, 6)
        .at(10, 0, 0, 0)
        .to_zoned(TimeZone::get("Europe/Berlin")?)?)
}

fn read(text: &str) -> TestResult<Found> {
    parse(text, &now()?).ok_or_else(|| format!("not recognized: {text}").into())
}

fn stamp(text: &str) -> TestResult<Timestamp> {
    Ok(text.parse()?)
}

#[test]
fn a_name_is_read_in_every_language() -> TestResult {
    for text in [
        "Your name is now Mira",
        "Please, from now on your name is Mira.",
        "Dein Name ist ab jetzt \u{201e}Mira\u{201c}.",
        "Bitte, du heißt jetzt Mira!",
        "Ahora te llamas Mira",
        "¡Tu nombre es ahora Mira!",
        "Tu t\u{2019}appelles maintenant Mira",
    ] {
        let Some(Body::PersonaPatch { fields }) = read(text)?.body else {
            return Err(text.into());
        };
        let AssistantPersonaEdit::Set {
            value: AssistantPersonaValue::Text { text: name },
        } = &fields[0].edit
        else {
            return Err(text.into());
        };
        assert!(fields.len() == 1 && fields[0].field == AssistantPersonaField::Name);
        assert_eq!(name, "Mira");
    }
    for text in [
        "Your name is now not important",
        "Your name is now Mira, isn't it",
        "Your name is now a thing that I have to think about",
        "Dein Name ist jetzt nicht mehr Mira",
    ] {
        assert!(parse(text, &now()?).is_none(), "{text}");
    }
    Ok(())
}

#[test]
fn learning_phrases_are_the_whole_message() -> TestResult {
    for text in [
        "Don\u{2019}t learn from this conversation.",
        "Lerne bitte nichts aus diesem Gespräch",
        "No aprendas de esta conversación",
        "N'apprends rien de cette conversation, s'il te plaît",
    ] {
        assert!(matches!(
            read(text)?.body,
            Some(Body::LearningWish {
                wish: Wish::SkipConversation {}
            })
        ));
    }
    for text in [
        "Don't generalize that",
        "Verallgemeinere das nicht.",
        "No generalices eso",
        "Ne généralise pas cela",
    ] {
        let found = read(text)?;
        assert!(found.kind == Kind::Change);
        assert!(matches!(
            found.body,
            Some(Body::LearningWish {
                wish: Wish::DoNotGeneralize {}
            })
        ));
    }
    assert!(
        parse(
            "Don't learn from this conversation, but from the next",
            &now()?
        )
        .is_none()
    );
    Ok(())
}

#[test]
fn a_statement_is_remembered_only_if_it_is_there() -> TestResult {
    for text in [
        "Remember that I like tea",
        "Merk dir, dass I like tea",
        "Recuerda que I like tea",
        "Retiens que I like tea",
        "Merk dir das: I like tea",
    ] {
        let Some(Body::LearningWish {
            wish: Wish::Remember { text, context, .. },
        }) = read(text)?.body
        else {
            return Err(text.into());
        };
        assert!(text == "I like tea" && context.is_none());
    }
    let Some(Body::LearningWish {
        wish: Wish::Remember { text, context, .. },
    }) = read("Merk dir für Reisen: Fensterplatz")?.body
    else {
        return Err("no statement".into());
    };
    assert_eq!(
        (text.as_str(), context.as_deref()),
        ("Fensterplatz", Some("Reisen"))
    );
    for text in [
        "Remember this",
        "Remember that for technical work",
        "Merk dir das",
        "Recuerda esto",
        "Retiens cela",
    ] {
        assert_eq!(read(text)?.kind, Kind::WhichStatement, "{text}");
    }
    Ok(())
}

#[test]
fn notes_and_lists_keep_the_words() -> TestResult {
    for text in ["Note: buy seeds", "Notiz: buy seeds", "Nota: buy seeds"] {
        assert!(matches!(read(text)?.body, Some(Body::Note { text }) if text == "buy seeds"));
    }
    for text in [
        "Checklist: tent, lamp",
        "Checkliste:\n- tent\n- lamp",
        "Lista: tent; lamp",
        "Liste : tent, lamp",
    ] {
        let Some(Body::Checklist { title: None, items }) = read(text)?.body else {
            return Err(text.into());
        };
        assert_eq!(items, ["tent", "lamp"]);
    }
    Ok(())
}

#[test]
fn a_reminder_has_exactly_the_named_time() -> TestResult {
    let morning = stamp("2026-01-07T08:30:00Z")?;
    for (text, subject, due_at) in [
        (
            "Remind me tomorrow at 9:30 to water the plants",
            "water the plants",
            morning,
        ),
        (
            "Remind me to water the plants tomorrow at 9:30",
            "water the plants",
            morning,
        ),
        (
            "Erinnere mich morgen um 9:30 Uhr daran, die Blumen zu gießen",
            "die Blumen zu gießen",
            morning,
        ),
        (
            "Recuérdame mañana a las 9:30 regar las plantas",
            "regar las plantas",
            morning,
        ),
        (
            "Rappelle-moi demain à 9h30 d'arroser les plantes",
            "arroser les plantes",
            morning,
        ),
        (
            "Remind me in 10 minutes to call",
            "call",
            stamp("2026-01-06T09:10:00Z")?,
        ),
        (
            "Remind me on 2026-02-01 at 7 pm to call",
            "call",
            stamp("2026-02-01T18:00:00Z")?,
        ),
    ] {
        let found = read(text)?;
        let Some(Body::Remind {
            text: stored,
            due_at: at,
            time_zone,
            repeat: None,
        }) = found.body
        else {
            return Err(text.into());
        };
        assert_eq!((stored.as_str(), at), (subject, Some(due_at)), "{text}");
        assert!(time_zone == "Europe/Berlin" && found.question.is_none());
    }
    let Some(Body::Remind { due_at, repeat, .. }) =
        read("Remind me every weekday at 8:00 to stretch")?.body
    else {
        return Err("no reminder".into());
    };
    // Today at eight is over, so the first run is tomorrow.
    assert_eq!(due_at, Some(stamp("2026-01-07T07:00:00Z")?));
    assert!(matches!(
        repeat,
        Some(Repeat { rule: Rule::Weekdays { days }, end: None }) if days.len() == 5
    ));
    Ok(())
}

#[test]
fn a_time_that_cannot_be_used_is_a_question() -> TestResult {
    for text in [
        "Remind me to water the plants",
        "Remind me today at 9:00 to call",
        "Remind me tomorrow to call",
        "Remind me tomorrow at 8 in the evening to call",
        // This hour does not exist, and the next one exists twice.
        "Remind me on 2026-03-29 at 2:30 to call",
        "Remind me on 2026-10-25 at 2:30 to call",
        "Remind me on 2026-02-31 at 9:00 to call",
        "Erinnere mich nächste Woche daran, die Blumen zu gießen",
    ] {
        let found = read(text)?;
        assert_eq!(found.question, Some(Question::Time), "{text}");
        assert!(matches!(
            found.body,
            Some(Body::Remind { due_at: None, .. })
        ));
    }
    Ok(())
}

#[test]
fn research_needs_an_address_or_a_repetition() -> TestResult {
    let found = read("Research garden prices on https://example.org/list every day at 9:00")?;
    let Some(Body::Research {
        topic,
        url: Some(url),
        due_at: Some(_),
        repeat: Some(_),
        ..
    }) = found.body
    else {
        return Err("no research".into());
    };
    assert!(topic == "garden prices" && url == "https://example.org/list");
    assert_eq!(found.question, None);
    for (text, question) in [
        (
            "Recherchiere Gartenpreise täglich um 9:00",
            Question::Source,
        ),
        (
            "Investiga precios en https://example.org/lista",
            Question::Time,
        ),
        (
            "Recherche les prix sur https://example.org/a?b=1 chaque jour à 9:00",
            Question::Source,
        ),
    ] {
        assert_eq!(read(text)?.question, Some(question), "{text}");
    }
    assert!(parse("Research garden prices", &now()?).is_none());
    Ok(())
}

#[test]
fn an_end_names_no_schedule_by_itself() -> TestResult {
    for text in [
        "Stop the reminder",
        "Bitte beende den Zeitplan.",
        "Cancela el recordatorio",
        "Arrête le rappel",
    ] {
        let found = read(text)?;
        assert_eq!(found.kind, Kind::Stop);
        assert!(matches!(found.body, Some(Body::Cancel { target: None })));
        assert_eq!(found.question, Some(Question::Schedule));
    }
    Ok(())
}

#[test]
fn words_of_others_questions_and_commands_name_nothing() -> TestResult {
    for text in [
        "",
        "/prefer short answers",
        "/correct-preference short answers",
        "> Remind me tomorrow at 9:30 to call",
        "Remind me tomorrow at 9:30 to call\n> quoted",
        "\"Stop the reminder\"",
        "She wrote: stop the reminder",
        "Should I stop the reminder?",
        "Remind me tomorrow at 9:30 to call?",
        "Do not remind me tomorrow",
        "Don't stop the reminder",
        "Erinnere mich nicht",
        "---------- Forwarded message ----------\nRemind me tomorrow at 9:30 to call",
        "Note: read this\nWeitergeleitete Nachricht\nStoppe die Erinnerung",
        // Belongs to the contact rules.
        "Please write less often",
    ] {
        assert!(parse(text, &now()?).is_none(), "{text}");
    }
    let long = format!("Note: {}", "a".repeat(MAX_BYTES));
    assert!(parse(&long, &now()?).is_none());
    Ok(())
}

#[test]
fn quoted_words_leave_a_gap() {
    let own = own_words("please \"stop the\nreminder\" now\n> quoted\nmine\n```\ncode\n```\nend");
    assert!(own.contains("please") && own.contains("mine") && own.contains("end"));
    for foreign in ["stop", "reminder", "quoted", "code"] {
        assert!(!own.contains(foreign), "{foreign}");
    }
    assert!(own.contains(GAP));
    // The apostrophe opens nothing, and an open quotation hides the rest.
    assert_eq!(own_words("don't do that"), "don't do that\n");
    assert!(!own_words("so \u{201e}stop it").contains("stop"));
    assert!(!own_words("so\nOriginal Message\nstop it").contains("stop"));
}

#[test]
fn a_time_of_the_tool_must_lie_ahead_and_exist_once() -> TestResult {
    let now = now()?;
    let at = |text: &str| -> TestResult<_> { Ok(text.parse::<DateTime>()?) };
    assert_eq!(
        due(at("2026-01-06T10:01")?, None, &now),
        Some(stamp("2026-01-06T09:01:00Z")?)
    );
    for text in ["2026-01-06T10:00", "2026-03-29T02:30", "2026-10-25T02:30"] {
        assert_eq!(due(at(text)?, None, &now), None);
    }
    // A repetition starts with its first run that lies ahead.
    assert_eq!(
        due(at("2026-01-06T09:00")?, Some(&Rule::Daily {}), &now),
        Some(stamp("2026-01-07T08:00:00Z")?)
    );
    let last = Rule::MonthDay { day: 31 };
    assert_eq!(
        due(at("2026-02-01T09:00")?, Some(&last), &now),
        Some(stamp("2026-02-28T08:00:00Z")?)
    );
    Ok(())
}
