//! Fixed phrases of the owner that name one change. They work without a model
//! and without the owner's class for tools, because they read only the owner's
//! own words and still need the confirmation. A phrase counts only at the
//! start of the message. Everything else belongs to the model. What a phrase
//! leaves open becomes a question and is never guessed. Only the wish to
//! discuss counts in any sentence, because it takes rights away and gives none.

use harw_protocol::uia::{
    AssistantIntentBody as Body, AssistantIntentQuestion as Question,
    AssistantIntentRepeat as Repeat, AssistantIntentRule as Rule, AssistantIntentWeekday as Day,
    AssistantIntentWish as Wish, AssistantPersonaEdit, AssistantPersonaField,
    AssistantPersonaFieldEdit, AssistantPersonaValue, is_safe_display_name,
};
use jiff::{
    SignedDuration, Timestamp, Zoned,
    civil::{Date, DateTime, Time},
};

const MAX_BYTES: usize = 2048;
const MAX_NAME_WORDS: usize = 5;
/// "for technical work"
const MAX_CONTEXT_WORDS: usize = 4;
/// The research schedule takes a shorter topic than the wire.
pub(super) const MAX_TOPIC_BYTES: usize = 128;
/// A time stands within this many words at the end of a sentence.
const TIME_WORDS: usize = 8;
const MAX_ITEMS: usize = 32;
/// Covers every rule here, also over a weekend.
const SCAN_DAYS: usize = 8;

/// Stands for removed words. No text of the owner may contain it.
pub(super) const GAP: char = '\0';
const PLEASE: [&str; 5] = [
    "please",
    "bitte",
    "por favor",
    "s'il te plaît",
    "s'il vous plaît",
];
/// After such a line the words are somebody else's.
const FORWARDED: [&str; 5] = [
    "forwarded message",
    "original message",
    "weitergeleitete nachricht",
    "mensaje reenviado",
    "message transféré",
];
/// The last pair is the one before it after [`clean`].
const QUOTES: [(char, char); 9] = [
    ('"', '"'),
    ('\u{201c}', '\u{201d}'),
    ('\u{201e}', '\u{201c}'),
    ('\u{201e}', '\u{201d}'),
    ('\u{ab}', '\u{bb}'),
    ('\u{bb}', '\u{ab}'),
    ('\u{201a}', '\u{2018}'),
    ('\u{2018}', '\u{2019}'),
    ('\u{2018}', '\''),
];

const NAME: &[&str] = &[
    "your name is now",
    "from now on your name is",
    "from now on, your name is",
    "dein name ist jetzt",
    "dein name ist ab jetzt",
    "du heißt jetzt",
    "du heisst jetzt",
    "ab jetzt heißt du",
    "ab jetzt heisst du",
    "tu nombre es ahora",
    "ahora te llamas",
    "ton nom est maintenant",
    "tu t'appelles maintenant",
];
/// A name never starts with one of these.
const NEGATION: [&str; 13] = [
    "not", "no", "never", "nicht", "kein", "keine", "nie", "nunca", "pas", "jamais", "plus",
    "nothing", "nichts",
];
const SKIP: &[&str] = &[
    "don't learn from this conversation",
    "do not learn from this conversation",
    "don't learn anything from this conversation",
    "do not learn anything from this conversation",
    "don't learn from this chat",
    "do not learn from this chat",
    "lerne nicht aus diesem gespräch",
    "lerne nichts aus diesem gespräch",
    "lern nicht aus diesem gespräch",
    "lern nichts aus diesem gespräch",
    "lerne bitte nicht aus diesem gespräch",
    "lerne bitte nichts aus diesem gespräch",
    "lerne nicht aus diesem chat",
    "lerne nichts aus diesem chat",
    "no aprendas de esta conversación",
    "no aprendas nada de esta conversación",
    "no aprendas de este chat",
    "n'apprends rien de cette conversation",
    "n'apprends pas de cette conversation",
    "n'apprenez rien de cette conversation",
];
const NO_RULE: &[&str] = &[
    "don't generalize that",
    "don't generalize this",
    "do not generalize that",
    "do not generalize this",
    "don't generalise that",
    "don't generalise this",
    "do not generalise that",
    "do not generalise this",
    "verallgemeinere das nicht",
    "verallgemeinere dies nicht",
    "verallgemeinere das bitte nicht",
    "no generalices eso",
    "no generalices esto",
    "ne généralise pas cela",
    "ne généralise pas ça",
    "ne généralisez pas cela",
];
/// The owner wants words only. Each is a whole sentence, so a longer one about
/// something else never restricts a message.
const DISCUSS: &[&str] = &[
    "only discuss, do not act",
    "only discuss, don't act",
    "do not act, only discuss",
    "don't act, only discuss",
    "only discuss this",
    "only discuss it",
    "let's only discuss this",
    "just discuss, do not act",
    "nur besprechen, nicht handeln",
    "nur besprechen, nicht ausführen",
    "nur besprechen, nichts tun",
    "nicht handeln, nur besprechen",
    "nur darüber reden, nichts tun",
    "solo hablar de ello, no actuar",
    "solo hablarlo, no actuar",
    "solo comentarlo, no hacer nada",
    "no actúes, solo hablemos",
    "seulement discuter, ne pas agir",
    "seulement en discuter, ne rien faire",
    "n'agis pas, discutons seulement",
];
/// Corrects the last exchange. Always the whole message.
const TAKEN_BACK: &[&str] = &[
    "i meant discuss it, not do it",
    "i meant to discuss it, not do it",
    "i meant to discuss it, not to do it",
    "i only meant to discuss it, not do it",
    "i wanted to discuss it, not do it",
    "ich meinte besprechen, nicht machen",
    "ich meinte besprechen, nicht tun",
    "ich wollte es besprechen, nicht machen",
    "ich wollte das nur besprechen, nicht machen",
    "quería hablarlo, no hacerlo",
    "me refería a hablarlo, no a hacerlo",
    "je voulais en discuter, pas le faire",
    "je voulais dire en discuter, pas le faire",
];
/// A dash between two spaces ends a sentence like a full stop.
const DASHES: [&str; 3] = [" - ", " \u{2013} ", " \u{2014} "];
const REMEMBER: &[&str] = &[
    "remember that",
    "merk dir, dass",
    "merk dir dass",
    "merk dir bitte, dass",
    "merk dir bitte dass",
    "merke dir, dass",
    "merke dir dass",
    "merke dir bitte, dass",
    "merke dir bitte dass",
    "recuerda que",
    "retiens que",
    "retenez que",
];
/// Names a context before a colon.
const REMEMBER_FOR: &[&str] = &[
    "remember for",
    "merk dir für",
    "merke dir für",
    "recuerda para",
    "retiens pour",
    "retenez pour",
];
/// Points at something said before. Only a colon can bring a text.
const REMEMBER_THIS: &[&str] = &[
    "remember this",
    "remember that",
    "merk dir das",
    "merke dir das",
    "merk dir dies",
    "merke dir dies",
    "recuerda esto",
    "recuerda eso",
    "retiens cela",
    "retiens ça",
    "retiens ceci",
];
const FOR: [&str; 4] = ["for", "für", "para", "pour"];
const NOTE: &[&str] = &[
    "note:",
    "note :",
    "notiere:",
    "notiere :",
    "notiz:",
    "nota:",
    "nota :",
];
const CHECKLIST: &[&str] = &[
    "checklist:",
    "checklist :",
    "checkliste:",
    "checkliste :",
    "lista:",
    "lista :",
    "liste:",
    "liste :",
];
const REMIND: &[&str] = &[
    "remind me",
    "erinnere mich",
    "erinner mich",
    "recuérdame",
    "recuerdame",
    "rappelle-moi",
    "rappelez-moi",
];
/// Longer ones first.
const ABOUT: &[&str] = &[
    "daran, dass",
    "daran, ",
    "daran:",
    "daran ",
    "to",
    "about",
    "that",
    "an",
    "que",
    "de",
    "d'",
    ":",
];
const RESEARCH: &[&str] = &["research", "recherchiere", "investiga", "recherche"];
const STOP: &[&str] = &[
    "stop the reminder",
    "stop the schedule",
    "cancel the reminder",
    "cancel the schedule",
    "stoppe die erinnerung",
    "stoppe den zeitplan",
    "beende die erinnerung",
    "beende den zeitplan",
    "detén el recordatorio",
    "detén la programación",
    "cancela el recordatorio",
    "cancela la programación",
    "arrête le rappel",
    "arrête la planification",
    "annule le rappel",
    "annule la planification",
];

const DAYS: [(&str, i32); 8] = [
    ("today", 0),
    ("tomorrow", 1),
    ("heute", 0),
    ("morgen", 1),
    ("hoy", 0),
    ("mañana", 1),
    ("aujourd'hui", 0),
    ("demain", 1),
];
const ON: [&str; 4] = ["on", "am", "el", "le"];
const AT: [&str; 5] = ["at", "um", "a las", "a la", "à"];
const IN: [&str; 3] = ["in", "en", "dans"];
const MINUTES: [&str; 5] = ["minutes", "minute", "minuten", "minutos", "minuto"];
const HOURS: [&str; 8] = [
    "hours", "hour", "stunden", "stunde", "horas", "hora", "heures", "heure",
];
/// Behind a clock time with 24 hours.
const HOUR_WORDS: [&str; 6] = ["uhr", "heures", "heure", "horas", "h", "o'clock"];
const WHOLE_DAYS: [&str; 10] = [
    "days", "day", "tagen", "tage", "tag", "días", "día", "dias", "jours", "jour",
];
const EVERY_DAY: [&str; 9] = [
    "every day",
    "daily",
    "jeden tag",
    "täglich",
    "cada día",
    "todos los días",
    "chaque jour",
    "tous les jours",
    "diariamente",
];
const EVERY_WEEKDAY: [&str; 10] = [
    "on weekdays",
    "every weekday",
    "werktags",
    "an werktagen",
    "jeden werktag",
    "entre semana",
    "de lunes a viernes",
    "en semaine",
    "du lundi au vendredi",
    "los días laborables",
];
const WEEKDAYS: [Day; 5] = [
    Day::Monday,
    Day::Tuesday,
    Day::Wednesday,
    Day::Thursday,
    Day::Friday,
];
/// A part of the day after a clock time can move it by twelve hours. The host
/// asks instead of deciding that.
const DAY_PARTS: [&str; 20] = [
    "in the morning",
    "in the afternoon",
    "in the evening",
    "at night",
    "tonight",
    "morgens",
    "früh",
    "vormittags",
    "mittags",
    "nachmittags",
    "abends",
    "nachts",
    "de la mañana",
    "de la tarde",
    "de la noche",
    "de la madrugada",
    "du matin",
    "du soir",
    "de l'après-midi",
    "de la nuit",
];
/// Shows that words before the subject mean a time which cannot be used.
const TIME_HINTS: &[&str] = &[
    "today",
    "tomorrow",
    "tonight",
    "later",
    "soon",
    "noon",
    "midnight",
    "morning",
    "afternoon",
    "evening",
    "night",
    "next",
    "week",
    "month",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "every",
    "daily",
    "weekdays",
    "heute",
    "morgen",
    "übermorgen",
    "später",
    "bald",
    "mittag",
    "abend",
    "abends",
    "nacht",
    "nächste",
    "nächsten",
    "woche",
    "monat",
    "montag",
    "dienstag",
    "mittwoch",
    "donnerstag",
    "freitag",
    "samstag",
    "sonntag",
    "jeden",
    "täglich",
    "werktags",
    "hoy",
    "mañana",
    "luego",
    "tarde",
    "noche",
    "próximo",
    "próxima",
    "semana",
    "mes",
    "lunes",
    "martes",
    "miércoles",
    "jueves",
    "viernes",
    "sábado",
    "domingo",
    "cada",
    "todos",
    "aujourd'hui",
    "demain",
    "bientôt",
    "midi",
    "minuit",
    "matin",
    "soir",
    "prochain",
    "prochaine",
    "semaine",
    "mois",
    "lundi",
    "mardi",
    "mercredi",
    "jeudi",
    "vendredi",
    "samedi",
    "dimanche",
    "chaque",
    "tous",
];
/// Words between a topic and the address that follows it.
const CONNECT: [&str; 16] = [
    "on", "at", "from", "in", "via", "using", "auf", "unter", "von", "bei", "mit", "en", "de",
    "desde", "sur", "dans",
];

/// What the reply to a recognized phrase has to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// One proposal, possibly with an open question.
    Change,
    /// A schedule shall end. The host still has to find out which one.
    Stop,
    /// The owner takes back a request of the last exchange. Only an open
    /// proposal of it can end.
    Discussed,
    /// The message points at a statement without repeating it.
    WhichStatement,
}

#[derive(Clone)]
pub(crate) struct Found {
    pub(crate) kind: Kind,
    /// None means recognized, but nothing can be proposed.
    pub(crate) body: Option<Body>,
    pub(crate) question: Option<Question>,
}

fn change(body: Body, question: Option<Question>) -> Found {
    Found {
        kind: Kind::Change,
        body: Some(body),
        question,
    }
}

fn nothing(kind: Kind) -> Found {
    Found {
        kind,
        body: None,
        question: None,
    }
}

/// The one change that a message of the owner names, in the time zone of
/// `now`.
pub(crate) fn parse(text: &str, now: &Zoned) -> Option<Found> {
    let text = spoken(text)?;
    let text = text.as_str();
    name(text)
        .or_else(|| whole(text))
        .or_else(|| remember(text))
        .or_else(|| note(text))
        .or_else(|| remind(text, now))
        .or_else(|| research(text, now))
        .filter(|found| found.body.as_ref().is_none_or(Body::valid))
}

/// A whole message that can be a phrase, without a word for please in front.
fn spoken(text: &str) -> Option<String> {
    if text.len() > MAX_BYTES || text.trim_start().starts_with('/') || foreign(text) {
        return None;
    }
    let text = clean(text);
    let text = polite(&text);
    (!text.is_empty() && !text.ends_with('?')).then(|| text.to_owned())
}

/// Whether the whole message says that the last request was meant for
/// discussion only.
pub(crate) fn takes_back(text: &str) -> bool {
    spoken(text).is_some_and(|text| TAKEN_BACK.contains(&ended(&text).to_lowercase().as_str()))
}

/// Whether the owner allows no action for this message. One sentence of the
/// owner is enough, wherever it stands and however long the message is.
pub(crate) fn discusses(text: &str) -> bool {
    if takes_back(text) {
        return true;
    }
    let Some(text) = question(text) else {
        return false;
    };
    let mut text = clean(&own_words(text));
    for dash in DASHES {
        text = text.replace(dash, "\n");
    }
    text.split_inclusive([GAP, '\n', '.', '!', '?', ';', ':'])
        .filter(|part| !part.ends_with('?'))
        .any(|part| {
            let part = part.trim_end_matches([GAP, '\n', ';', ':']);
            let part = ended(polite(item(part))).to_lowercase();
            DISCUSS.iter().any(|phrase| {
                part.strip_suffix(phrase)
                    .is_some_and(|before| before.is_empty() || before.ends_with(", "))
            })
        })
}

/// The words behind a directive and what it selects. A client can write
/// `/recall-spaces` by itself. None for a fact that the owner dictates.
fn question(text: &str) -> Option<&str> {
    if !text.starts_with('/') {
        return Some(text);
    }
    let word = |text: &str| text.find(char::is_whitespace).unwrap_or(text.len());
    let (directive, rest) = text.split_at(word(text));
    let rest = rest.trim_start();
    match directive {
        "/remember" => None,
        "/recall" | "/recall+persona" | "/recall-spaces" | "/recall-spaces+persona" => {
            Some(&rest[word(rest)..])
        }
        _ if rest.starts_with("--") => Some(&rest[word(rest)..]),
        _ => Some(rest),
    }
}

/// Contains words that are certainly not the owner's.
fn foreign(text: &str) -> bool {
    text.lines().any(|line| line.trim_start().starts_with('>')) || forwarded(text).is_some()
}

/// Where a forwarded message or an earlier one below a reply starts. The
/// lookup keeps the byte positions of the original text.
fn forwarded(text: &str) -> Option<usize> {
    text.char_indices()
        .map(|(at, _)| at)
        .find(|at| FORWARDED.iter().any(|marker| starts(&text[*at..], marker)))
}

fn starts(text: &str, phrase: &str) -> bool {
    beyond(text, phrase).is_some()
}

/// The owner's own words: without quoted lines, code, quotations and anything
/// that was forwarded. An opened quotation without an end hides the rest. Each
/// gap is a [`GAP`], because the words around it are no sentence of the owner.
pub(crate) fn own_words(text: &str) -> String {
    let text = forwarded(text).map_or(text, |at| &text[..at]);
    let mut own = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.lines() {
        let start = line.trim_start();
        if start.starts_with("```") || start.starts_with("~~~") {
            fenced = !fenced;
            own.push(GAP);
        } else if fenced || start.starts_with('>') {
            own.push(GAP);
        } else {
            own.push_str(line);
            own.push('\n');
        }
    }
    let mut words = String::with_capacity(own.len());
    let mut rest = own.as_str();
    while let Some(at) = rest.find(opens) {
        words.push_str(&rest[..at]);
        words.push(GAP);
        let quoted = &rest[at..];
        let mut inner = quoted.chars();
        let open = inner.next().unwrap_or_default();
        let inner = inner.as_str();
        match inner.find(|ch: char| QUOTES.contains(&(open, ch))) {
            Some(end) => {
                let mut after = inner[end..].chars();
                after.next();
                rest = after.as_str();
            }
            // A single plain mark can also be a sign for inches.
            None if open == '"' => rest = inner,
            None => return words,
        }
    }
    words.push_str(rest);
    words
}

/// The simple mark also closes, so the apostrophe never opens a quotation.
fn opens(ch: char) -> bool {
    QUOTES.iter().any(|(open, _)| *open == ch)
}

/// One kind of apostrophe and one space between words. Lines stay.
fn clean(text: &str) -> String {
    let text = text.replace('\u{2019}', "'");
    let lines: Vec<_> = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    lines.join("\n").trim().to_owned()
}

/// The rest behind `phrase`, which is written in lower case.
fn beyond<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let mut rest = text.chars();
    for wanted in phrase.chars() {
        let mut lower = rest.next()?.to_lowercase();
        if lower.next() != Some(wanted) || lower.next().is_some() {
            return None;
        }
    }
    Some(rest.as_str())
}

/// Like [`beyond`], but the phrase must end with its word.
fn after<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let rest = beyond(text, phrase)?;
    let inside = phrase.ends_with(char::is_alphanumeric) && rest.starts_with(char::is_alphanumeric);
    (!inside).then(|| rest.trim_start())
}

fn after_any<'a>(text: &'a str, phrases: &[&str]) -> Option<&'a str> {
    phrases.iter().find_map(|phrase| after(text, phrase))
}

/// Without a word for please at the start.
fn polite(text: &str) -> &str {
    let text = text.trim_start_matches(['¡', ',', ' ']);
    after_any(text, &PLEASE).map_or(text, |rest| rest.trim_start_matches([',', ' ']))
}

/// Without a final mark and a word for please at the end.
fn ended(text: &str) -> &str {
    let text = text.trim_end_matches(['.', '!', ' ']);
    for word in PLEASE {
        let split = text
            .char_indices()
            .rev()
            .nth(word.chars().count().saturating_sub(1))
            .map(|(at, _)| text.split_at(at));
        if let Some((before, last)) = split
            && beyond(last, word) == Some("")
            && before.ends_with(' ')
        {
            return before.trim_end_matches([',', ' ']);
        }
    }
    text
}

/// The words inside, if one pair of marks encloses the whole text.
fn unquoted(text: &str) -> &str {
    let text = text.trim();
    QUOTES
        .iter()
        .find_map(|(open, close)| {
            let inner = text.strip_prefix(*open)?.strip_suffix(*close)?;
            (!inner.contains([*open, *close])).then(|| inner.trim())
        })
        .unwrap_or(text)
}

fn name(text: &str) -> Option<Found> {
    let rest = after_any(text, NAME)?;
    let name = unquoted(ended(rest.trim_start_matches([':', ' '])));
    let words: Vec<_> = name.split_whitespace().collect();
    let first = words.first()?.to_lowercase();
    if words.len() > MAX_NAME_WORDS
        || name.contains(['\n', ',', ';', ':', '?', '!', '"'])
        || name.contains(opens)
        || NEGATION.contains(&first.as_str())
        || !is_safe_display_name(name)
    {
        return None;
    }
    let edit = AssistantPersonaFieldEdit {
        field: AssistantPersonaField::Name,
        edit: AssistantPersonaEdit::Set {
            value: AssistantPersonaValue::Text {
                text: name.to_owned(),
            },
        },
    };
    Some(change(Body::PersonaPatch { fields: vec![edit] }, None))
}

/// Phrases that are the whole message.
fn whole(text: &str) -> Option<Found> {
    let text = ended(text).to_lowercase();
    let is = |phrases: &[&str]| phrases.contains(&text.as_str());
    if is(SKIP) {
        let wish = Wish::SkipConversation {};
        return Some(change(Body::LearningWish { wish }, None));
    }
    if is(NO_RULE) {
        let wish = Wish::DoNotGeneralize {};
        return Some(change(Body::LearningWish { wish }, None));
    }
    if is(TAKEN_BACK) {
        return Some(nothing(Kind::Discussed));
    }
    is(STOP).then(|| Found {
        kind: Kind::Stop,
        body: Some(Body::Cancel { target: None }),
        question: Some(Question::Schedule),
    })
}

fn remember(text: &str) -> Option<Found> {
    let wanted = |text: &str, context: Option<&str>| {
        let text = unquoted(text);
        (!text.is_empty()).then(|| {
            change(
                Body::LearningWish {
                    wish: Wish::Remember {
                        text: text.to_owned(),
                        scope: None,
                        context: context.map(str::to_owned),
                    },
                },
                None,
            )
        })
    };
    // "Remember that for technical work" names no statement, so this comes
    // before the statement after "that".
    if let Some(rest) = after_any(text, REMEMBER_THIS) {
        if let Some(rest) = rest.strip_prefix(':') {
            return wanted(rest, None);
        }
        let rest = ended(rest);
        let short = rest.split_whitespace().count() <= MAX_CONTEXT_WORDS;
        if rest.is_empty() || (short && after_any(rest, &FOR).is_some()) {
            return Some(nothing(Kind::WhichStatement));
        }
    }
    if let Some(rest) = after_any(text, REMEMBER_FOR) {
        let (context, statement) = rest.split_once(':')?;
        return wanted(statement, Some(context.trim()));
    }
    wanted(after_any(text, REMEMBER)?, None)
}

fn note(text: &str) -> Option<Found> {
    if let Some(rest) = after_any(text, NOTE) {
        let text = unquoted(rest).to_owned();
        return (!text.is_empty()).then(|| change(Body::Note { text }, None));
    }
    let rest = after_any(text, CHECKLIST)?;
    let split = ['\n', ';', ',']
        .into_iter()
        .find(|separator| rest.contains(*separator))
        .unwrap_or('\n');
    let items: Vec<_> = rest
        .split(split)
        .map(item)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    (1..=MAX_ITEMS)
        .contains(&items.len())
        .then(|| change(Body::Checklist { title: None, items }, None))
}

fn item(text: &str) -> &str {
    let mut text = text.trim();
    for bullet in ["- ", "* ", "\u{2022} ", "[ ] "] {
        text = text.strip_prefix(bullet).unwrap_or(text).trim_start();
    }
    text
}

/// A recognized time. `due_at` is None if it is past, does not exist or
/// exists twice on a change of the clocks, or needs a part of the day.
struct When {
    due_at: Option<Timestamp>,
    repeat: Option<Repeat>,
}

fn remind(text: &str, now: &Zoned) -> Option<Found> {
    let rest = polite(after_any(text, REMIND)?);
    let reminder = |text: &str, when: Option<When>| {
        let text = unquoted(text.trim_end_matches([',', ' ']));
        let (due_at, repeat) = when.map_or((None, None), |when| (when.due_at, when.repeat));
        (!text.is_empty()).then(|| {
            change(
                Body::Remind {
                    text: text.to_owned(),
                    due_at,
                    time_zone: zone_name(now),
                    repeat,
                },
                due_at.is_none().then_some(Question::Time),
            )
        })
    };
    if let Some((when, rest)) = time(rest, now) {
        if let Some(subject) = after_any(rest.trim_start_matches([',', ' ']), ABOUT) {
            return reminder(subject, Some(when));
        }
        // Only Spanish joins the subject without a word between them.
        if starts(text, "recu") && !rest.is_empty() && !rest.starts_with([',', ';']) {
            return reminder(rest, Some(when));
        }
    }
    if let Some(subject) = after_any(rest, ABOUT) {
        for at in word_starts(subject)
            .into_iter()
            .rev()
            .take(TIME_WORDS)
            .rev()
        {
            if at > 0
                && let Some((when, "")) = time(ended(&subject[at..]), now)
            {
                return reminder(&subject[..at], Some(when));
            }
        }
        return reminder(subject, None);
    }
    // The time stands before the subject, but it cannot be read.
    let word = word_starts(rest)
        .into_iter()
        .take(TIME_WORDS)
        .find_map(|at| Some((at, after_any(&rest[at..], ABOUT)?)));
    let colon = rest
        .split_once(": ")
        .map(|(before, subject)| (before.len(), subject));
    let (at, subject) = word.into_iter().chain(colon).min_by_key(|(at, _)| *at)?;
    let before = rest[..at].to_lowercase();
    let hinted = before.contains(|ch: char| ch.is_ascii_digit())
        || before
            .split(|ch: char| !ch.is_alphanumeric() && ch != '\'')
            .any(|word| TIME_HINTS.contains(&word));
    if hinted {
        reminder(subject, None)
    } else {
        None
    }
}

/// Only a request with an address or a repetition can become a schedule.
fn research(text: &str, now: &Zoned) -> Option<Found> {
    let rest = polite(after_any(text, RESEARCH)?).trim_start_matches([':', ' ']);
    let mut before = rest;
    let mut behind = "";
    let mut repetition = None;
    for at in word_starts(rest) {
        if let Some((when, tail)) = every(&rest[at..], now) {
            (before, behind) = (&rest[..at], tail);
            repetition = Some(when);
            break;
        }
    }
    let mut topic: Vec<&str> = Vec::new();
    let mut address = None;
    for word in before.split_whitespace().chain(behind.split_whitespace()) {
        let bare = word.trim_matches(['"', '(', ')', '<', '>', ',', '.', ';', '!']);
        if !starts(bare, "https://") {
            topic.push(word);
        } else if address.replace(bare).is_some() {
            // Two addresses need a decision that no phrase makes.
            return None;
        } else {
            while topic
                .last()
                .is_some_and(|word| CONNECT.contains(&word.to_lowercase().as_str()))
            {
                topic.pop();
            }
        }
    }
    if address.is_none() && repetition.is_none() {
        return None;
    }
    let topic = topic.join(" ");
    let topic = unquoted(ended(&topic).trim_matches([',', ':', ';', ' '])).to_owned();
    if topic.is_empty() || topic.len() > MAX_TOPIC_BYTES {
        return None;
    }
    // The research schedule takes only a plain address.
    let url = address
        .filter(|address| !address.contains(['?', '#', '\\']))
        .map(str::to_owned);
    let (due_at, repeat) = repetition.map_or((None, None), |when| (when.due_at, when.repeat));
    let question = if url.is_none() {
        Some(Question::Source)
    } else if due_at.is_none() {
        Some(Question::Time)
    } else {
        None
    };
    Some(change(
        Body::Research {
            topic,
            url,
            due_at,
            time_zone: zone_name(now),
            repeat,
        },
        question,
    ))
}

pub(crate) fn zone_name(now: &Zoned) -> String {
    now.time_zone().iana_name().unwrap_or("UTC").to_owned()
}

/// Byte positions where a word starts.
fn word_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut gap = true;
    for (at, ch) in text.char_indices() {
        if gap && !ch.is_whitespace() {
            starts.push(at);
        }
        gap = ch.is_whitespace();
    }
    starts
}

/// A time at the start of the text and the rest behind it.
fn time<'a>(text: &'a str, now: &Zoned) -> Option<(When, &'a str)> {
    if let Some(found) = every(text, now) {
        return Some(found);
    }
    if let Some(rest) = after_any(text, &IN)
        && let Some((due_at, rest)) = later(rest, now)
    {
        let when = When {
            due_at,
            repeat: None,
        };
        return Some((when, rest));
    }
    let (date, rest) = day(text, now)?;
    let (clock, rest) = at(rest)?;
    let due_at = date
        .zip(clock)
        .and_then(|(date, clock)| instant(date, clock, now))
        .filter(|at| *at > now.timestamp());
    let when = When {
        due_at,
        repeat: None,
    };
    Some((when, rest))
}

/// A date that does not exist is recognized, but it cannot be used.
fn day<'a>(text: &'a str, now: &Zoned) -> Option<(Option<Date>, &'a str)> {
    for (word, days) in DAYS {
        if let Some(rest) = after(text, word) {
            return Some((after_days(now, days), rest));
        }
    }
    let text = after_any(text, &ON).unwrap_or(text);
    let written = text.get(..10)?;
    let shape = written.bytes().enumerate().all(|(i, byte)| match i {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    let rest = &text[10..];
    (shape && !rest.starts_with(char::is_alphanumeric))
        .then(|| (written.parse().ok(), rest.trim_start()))
}

fn after_days(now: &Zoned, days: i32) -> Option<Date> {
    now.date()
        .checked_add(jiff::Span::new().try_days(days).ok()?)
        .ok()
}

/// "at 9:30". The word can be missing only before minutes. A time with a part
/// of the day is recognized, but it cannot be used.
fn at(text: &str) -> Option<(Option<Time>, &str)> {
    let text = text.trim_start_matches([',', ' ']);
    let marked = after_any(text, &AT);
    let (clock, minutes, rest) = clock(marked.unwrap_or(text))?;
    if marked.is_none() && !minutes {
        return None;
    }
    match after_any(rest, &DAY_PARTS) {
        Some(rest) => Some((None, rest)),
        None => Some((clock, rest)),
    }
}

/// A clock time, whether it has minutes, and the rest.
fn clock(text: &str) -> Option<(Option<Time>, bool, &str)> {
    let (hour, mut rest) = number(text, 2)?;
    let mut minutes = None;
    if let Some(tail) = rest
        .strip_prefix([':', 'h', 'H'])
        .or_else(|| rest.strip_prefix(" h "))
        && let Some((minute, behind)) = number(tail, 2)
        && tail.len() - behind.len() == 2
    {
        minutes = Some(minute);
        rest = behind;
    }
    let tail = rest.trim_start();
    let twelve = [
        ("a.m.", 0),
        ("a.m", 0),
        ("am", 0),
        ("p.m.", 12),
        ("p.m", 12),
        ("pm", 12),
    ]
    .into_iter()
    .find_map(|(word, add)| Some((add, after(tail, word)?)));
    let (hour, rest) = if let Some((add, rest)) = twelve {
        ((1..=12).contains(&hour).then_some(hour % 12 + add), rest)
    } else if let Some(rest) = after_any(tail, &HOUR_WORDS) {
        (Some(hour), rest)
    } else if rest.starts_with(char::is_alphanumeric) {
        // The digits only start a word.
        return None;
    } else {
        (Some(hour), tail)
    };
    let time = hour.and_then(|hour| {
        Time::new(
            i8::try_from(hour).ok()?,
            i8::try_from(minutes.unwrap_or(0)).ok()?,
            0,
            0,
        )
        .ok()
    });
    Some((time, minutes.is_some(), rest))
}

/// At most `digits` digits which are the whole number.
fn number(text: &str, digits: usize) -> Option<(u32, &str)> {
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 || end > digits {
        return None;
    }
    Some((text[..end].parse().ok()?, &text[end..]))
}

/// "in 10 minutes" from now, in whole seconds.
fn later<'a>(text: &'a str, now: &Zoned) -> Option<(Option<Timestamp>, &'a str)> {
    let (count, rest) = number(text, 4)?;
    let rest = rest.trim_start();
    let whole = |at: Timestamp| Timestamp::from_second(at.as_second()).ok();
    let plus = |seconds: i64| {
        now.timestamp()
            .checked_add(SignedDuration::from_secs(i64::from(count) * seconds))
            .ok()
            .and_then(whole)
    };
    let (due_at, rest) = if let Some(rest) = after_any(rest, &MINUTES) {
        (plus(60), rest)
    } else if let Some(rest) = after_any(rest, &HOURS) {
        (plus(3600), rest)
    } else {
        let rest = after_any(rest, &WHOLE_DAYS)?;
        let time = now.time();
        let time = Time::new(time.hour(), time.minute(), time.second(), 0).ok()?;
        let date = i32::try_from(count)
            .ok()
            .and_then(|days| after_days(now, days));
        (date.and_then(|date| instant(date, time, now)), rest)
    };
    Some((due_at.filter(|at| *at > now.timestamp()), rest))
}

/// A repetition with its first run. Without a clock time it stays open.
fn every<'a>(text: &'a str, now: &Zoned) -> Option<(When, &'a str)> {
    let (rule, rest) = if let Some(rest) = after_any(text, &EVERY_DAY) {
        (Rule::Daily {}, rest)
    } else {
        let days = WEEKDAYS.to_vec();
        (Rule::Weekdays { days }, after_any(text, &EVERY_WEEKDAY)?)
    };
    let (clock, rest) = at(rest).unwrap_or((None, rest));
    let due_at = clock.and_then(|clock| first(&rule, now.date(), clock, now));
    let repeat = Some(Repeat { rule, end: None });
    Some((When { due_at, repeat }, rest))
}

/// The first run of a rule from `start` on that lies in the future. None if
/// exactly this one falls into a change of the clocks.
fn first(rule: &Rule, start: Date, clock: Time, now: &Zoned) -> Option<Timestamp> {
    let days = match rule {
        Rule::MonthDay { .. } => 32,
        _ => SCAN_DAYS,
    };
    for date in std::iter::successors(Some(start), |date| date.tomorrow().ok()).take(days) {
        if !includes(rule, date) {
            continue;
        }
        let found = now
            .time_zone()
            .to_ambiguous_timestamp(date.to_datetime(clock));
        if found.compatible().ok()? > now.timestamp() {
            return found.unambiguous().ok();
        }
    }
    None
}

/// A local time that the tool names, for a repetition its first run. None if it
/// is past or falls into a change of the clocks, so that the owner is asked.
pub(crate) fn due(at: DateTime, rule: Option<&Rule>, now: &Zoned) -> Option<Timestamp> {
    match rule {
        Some(rule) => first(rule, at.date(), at.time(), now),
        None => instant(at.date(), at.time(), now).filter(|due_at| *due_at > now.timestamp()),
    }
}

/// The last day of a shorter month stands for a day which it does not have,
/// as in the schedules.
pub(super) fn includes(rule: &Rule, date: Date) -> bool {
    match rule {
        Rule::Daily {} => true,
        Rule::Weekdays { days } => days.iter().any(|day| {
            i8::try_from(1 + *day as u8).ok() == Some(date.weekday().to_monday_one_offset())
        }),
        Rule::MonthDay { day } => {
            i8::try_from(*day).is_ok_and(|day| date.day() == day.min(date.days_in_month()))
        }
    }
}

/// None on a change of the clocks, when the local time does not exist or
/// exists twice.
fn instant(date: Date, clock: Time, now: &Zoned) -> Option<Timestamp> {
    now.time_zone()
        .to_ambiguous_timestamp(date.to_datetime(clock))
        .unambiguous()
        .ok()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod phrase_tests {
    use jiff::{civil::date, tz::TimeZone};

    use super::*;

    #[test]
    fn a_message_for_discussion_is_known_in_every_language() {
        for phrase in [
            "Only discuss, do not act",
            "Don\u{2019}t act, only discuss",
            "Nur besprechen, nicht handeln",
            "Solo hablarlo, no actuar",
            "No actúes, solo hablemos",
            "Seulement discuter, ne pas agir",
            "N\u{2019}agis pas, discutons seulement",
        ] {
            for text in [
                format!("{phrase}."),
                format!("Please, {phrase}"),
                format!("Delete the old folder. {phrase}!"),
                format!("Delete the old folder, {phrase}"),
                format!("Delete the old folder \u{2013} {phrase}"),
                format!("{phrase}: delete the old folder"),
                format!("Is that a good idea?\n{phrase}"),
                format!("/recall-spaces one:x {phrase}"),
                format!("/persona {phrase}"),
                format!("{}. {phrase}", "a".repeat(MAX_BYTES)),
            ] {
                assert!(discusses(&text), "{text}");
                assert!(!takes_back(&text), "{text}");
            }
        }
    }

    #[test]
    fn a_correction_is_the_whole_message() {
        for phrase in [
            "I meant discuss it, not do it",
            "Ich meinte besprechen, nicht machen",
            "Quería hablarlo, no hacerlo",
            "Je voulais en discuter, pas le faire",
        ] {
            let text = format!("{phrase}.");
            assert!(takes_back(&text) && discusses(&text), "{text}");
            for text in [
                format!("{phrase}?"),
                format!("\"{phrase}\""),
                format!("> {phrase}"),
                format!("{phrase}, but now delete the folder"),
                format!("/remember {phrase}"),
            ] {
                assert!(!takes_back(&text), "{text}");
            }
        }
    }

    #[test]
    fn words_that_are_no_instruction_restrict_nothing() {
        for text in [
            "",
            "Delete the old folder",
            "Only discuss pricing with Bob",
            "Should we only discuss this?",
            "Only discuss this?",
            "Bob wrote \"only discuss, do not act\" to me",
            "> Only discuss, do not act\nWhat does he want",
            "```\nonly discuss, do not act\n```\nExplain that",
            "Look at this\nForwarded message\nOnly discuss, do not act",
            "/remember only discuss this",
        ] {
            assert!(!discusses(text), "{text}");
        }
    }

    #[test]
    fn an_exclusion_is_a_proposal_and_a_correction_is_none() -> Result<(), jiff::Error> {
        let now = date(2026, 1, 6)
            .at(10, 0, 0, 0)
            .to_zoned(TimeZone::get("Europe/Berlin")?)?;
        let found = parse("Do not generalize that.", &now);
        assert!(found.is_some_and(|found| {
            found.kind == Kind::Change
                && found.question.is_none()
                && matches!(
                    found.body,
                    Some(Body::LearningWish {
                        wish: Wish::DoNotGeneralize {}
                    })
                )
        }));
        let found = parse("I meant discuss it, not do it", &now);
        assert!(found.is_some_and(|found| found.kind == Kind::Discussed && found.body.is_none()));
        Ok(())
    }
}
