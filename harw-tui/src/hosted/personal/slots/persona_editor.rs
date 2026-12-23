//! Identity and personality of the assistant. A draft is plain data that
//! travels inside the offered commands. It carries no right, and only the
//! driver turns it into a change that the host previews first.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantLearnedField, AssistantLearnedValue, AssistantLearningScope, AssistantPersonaAge,
    AssistantPersonaAnniversary, AssistantPersonaChange, AssistantPersonaDocument,
    AssistantPersonaEdit, AssistantPersonaField, AssistantPersonaFieldEdit,
    AssistantPersonaFieldRow, AssistantPersonaInitiative, AssistantPersonaLeapDay,
    AssistantPersonaLearning, AssistantPersonaLearningMode, AssistantPersonaMonthDay,
    AssistantPersonaOrigin, AssistantPersonaRefusal, AssistantPersonaSource, AssistantPersonaValue,
    is_safe_display_name,
};
use jiff::{Timestamp, Zoned, civil::Date, tz::TimeZone};
use std::num::NonZeroU64;
use zeroize::Zeroizing;

// These bounds mirror the request, which the driver validates as a whole.
const LABELS: usize = 16;
const LABEL_CHARS: usize = 96;
const NAME_CHARS: usize = 80;
const DESCRIPTION_CHARS: usize = 1024;
const AGE_YEARS: u16 = 9_999;
const ZONE_BYTES: usize = 96;
const PATH_BYTES: usize = 4_096;
/// Longest encoding of one character.
const CHAR_BYTES: usize = 4;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// The current values.
    Open,
    /// Shows the entries of a local draft. Nothing is sent.
    Draft(Box<Draft>),
    /// The choices for one field of the draft. Nothing is sent.
    Field {
        draft: Box<Draft>,
        field: AssistantPersonaField,
    },
    /// Host preview of exactly this change.
    Preview {
        owner: String,
        expected: u64,
        change: AssistantPersonaChange,
        /// Entries that stay available after the preview.
        draft: Option<Box<Draft>>,
    },
    /// Sends exactly the previewed change once.
    Apply(Box<Confirmed>),
    /// The rule that decides how the assistant may learn.
    Learning,
    /// Newest first and strictly older than `before`.
    History { before: Option<u64> },
    /// Shows the chosen files. With `check` the driver reads them and asks the
    /// host for a preview.
    Import { form: Box<ImportForm>, check: bool },
    /// Writes the exported persona to this new private file.
    Export { path: String },
}

/// Entries that are not previewed yet, next to the values that they change.
#[derive(Clone)]
pub struct Draft {
    /// Binds the entries to one assistant. The driver compares it.
    pub owner: String,
    pub expected: u64,
    pub rows: Vec<AssistantPersonaFieldRow>,
    pub edits: Vec<AssistantPersonaFieldEdit>,
}

/// One host preview with the request ID that names it forever.
#[derive(Clone)]
pub struct Confirmed {
    pub owner: String,
    pub expected: u64,
    pub change: AssistantPersonaChange,
    pub review: String,
    pub review_until: Timestamp,
    pub request_id: String,
    /// The owner confirmed that the new name becomes visible to others.
    pub share_name: bool,
    pub grant: NonZeroU64,
    pub draft: Option<Box<Draft>>,
}

/// Typed paths of an import. An empty path is no file.
#[derive(Clone, Default)]
pub struct ImportForm {
    pub owner: String,
    pub expected: u64,
    pub toml: String,
    pub identity: String,
    pub personality: String,
    pub user: String,
}

impl ImportForm {
    #[must_use]
    pub fn path(&self, document: AssistantPersonaDocument) -> &str {
        match document {
            AssistantPersonaDocument::Toml => &self.toml,
            AssistantPersonaDocument::Identity => &self.identity,
            AssistantPersonaDocument::Personality => &self.personality,
            AssistantPersonaDocument::User => &self.user,
        }
    }

    fn with(mut self, document: AssistantPersonaDocument, path: &str) -> Self {
        let place = match document {
            AssistantPersonaDocument::Toml => &mut self.toml,
            AssistantPersonaDocument::Identity => &mut self.identity,
            AssistantPersonaDocument::Personality => &mut self.personality,
            AssistantPersonaDocument::User => &mut self.user,
        };
        path.clone_into(place);
        self
    }
}

/// How a field is entered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Text,
    Labels,
    Age,
    Initiative,
    Anniversary,
}

#[must_use]
pub const fn kind(field: AssistantPersonaField) -> Kind {
    use AssistantPersonaField as F;
    match field {
        F::Pronouns | F::Traits | F::Interests => Kind::Labels,
        F::Age => Kind::Age,
        F::Initiative => Kind::Initiative,
        F::Anniversary => Kind::Anniversary,
        F::Name
        | F::SelfDescription
        | F::Gender
        | F::FormOfAddress
        | F::UserFormOfAddress
        | F::Language
        | F::Humor
        | F::CommunicationStyle
        | F::WorkingStyle
        | F::RelationshipStyle => Kind::Text,
    }
}

const fn text_chars(field: AssistantPersonaField) -> usize {
    match field {
        AssistantPersonaField::Name => NAME_CHARS,
        AssistantPersonaField::SelfDescription => DESCRIPTION_CHARS,
        _ => LABEL_CHARS,
    }
}

/// The age modes that need typed values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgeMode {
    /// Years on one line.
    Fixed,
    /// Date, time zone and optionally the leap-day rule on separate lines.
    BirthDate,
    /// Years, date, birthday or `-`, time zone and optionally the leap-day
    /// rule on separate lines.
    Anchored,
}

fn plain(text: &str, chars: usize) -> bool {
    !text.is_empty() && text.chars().count() <= chars && !text.chars().any(char::is_control)
}

impl Draft {
    #[must_use]
    pub fn new(owner: String, expected: u64, rows: Vec<AssistantPersonaFieldRow>) -> Self {
        Self {
            owner,
            expected,
            rows,
            edits: Vec::new(),
        }
    }

    /// The general row. A row for one language is a value of its own and
    /// cannot be edited.
    #[must_use]
    pub fn row(&self, field: AssistantPersonaField) -> Option<&AssistantPersonaFieldRow> {
        self.rows
            .iter()
            .find(|row| row.field == field && row.language.is_none())
    }

    #[must_use]
    pub fn edit(&self, field: AssistantPersonaField) -> Option<&AssistantPersonaEdit> {
        self.edits
            .iter()
            .find(|row| row.field == field)
            .map(|row| &row.edit)
    }

    /// The own entry, or else the current value.
    #[must_use]
    pub fn value(&self, field: AssistantPersonaField) -> Option<&AssistantPersonaValue> {
        match self.edit(field) {
            Some(AssistantPersonaEdit::Set { value }) => Some(value),
            Some(AssistantPersonaEdit::Inherit {}) => None,
            None => self.row(field)?.value.as_ref(),
        }
    }

    fn change(mut self, field: AssistantPersonaField, edit: AssistantPersonaEdit) -> Self {
        match self.edits.iter_mut().find(|row| row.field == field) {
            Some(row) => row.edit = edit,
            None => self.edits.push(AssistantPersonaFieldEdit { field, edit }),
        }
        self
    }

    #[must_use]
    pub fn set(self, field: AssistantPersonaField, value: AssistantPersonaValue) -> Self {
        self.change(field, AssistantPersonaEdit::Set { value })
    }

    /// Drops the own value on the host after the confirmation.
    #[must_use]
    pub fn inherit(self, field: AssistantPersonaField) -> Self {
        self.change(field, AssistantPersonaEdit::Inherit {})
    }

    /// Takes the entry out of the draft again.
    #[must_use]
    pub fn keep(mut self, field: AssistantPersonaField) -> Self {
        self.edits.retain(|row| row.field != field);
        self
    }

    /// The draft with one typed text or list. None if the entry does not fit.
    /// An empty text is no value, and an empty list has its own choice.
    #[must_use]
    pub fn with(&self, field: AssistantPersonaField, text: &str) -> Option<Self> {
        let value = match kind(field) {
            Kind::Text => {
                let line = text.trim();
                if !plain(line, text_chars(field))
                    || (field == AssistantPersonaField::Name && !is_safe_display_name(line))
                {
                    return None;
                }
                AssistantPersonaValue::Text { text: line.into() }
            }
            Kind::Labels => {
                let mut labels: Vec<String> = Vec::new();
                for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                    if labels.len() == LABELS
                        || !plain(line, LABEL_CHARS)
                        || labels.iter().any(|label| label == line)
                    {
                        return None;
                    }
                    labels.push(line.into());
                }
                if labels.is_empty() {
                    return None;
                }
                AssistantPersonaValue::Labels { labels }
            }
            Kind::Age | Kind::Initiative | Kind::Anniversary => return None,
        };
        Some(self.clone().set(field, value))
    }

    /// The draft with one typed age. None if the entry does not fit.
    #[must_use]
    pub fn with_age(&self, mode: AgeMode, text: &str) -> Option<Self> {
        let age = parse_age(mode, text)?;
        Some(self.clone().set(
            AssistantPersonaField::Age,
            AssistantPersonaValue::Age { age },
        ))
    }

    fn text(&self, field: AssistantPersonaField) -> String {
        match self.value(field) {
            Some(AssistantPersonaValue::Text { text }) => text.clone(),
            Some(AssistantPersonaValue::Labels { labels }) => labels.join("\n"),
            _ => String::new(),
        }
    }

    fn age_text(&self, mode: AgeMode) -> String {
        let stored = match self.value(AssistantPersonaField::Age) {
            Some(AssistantPersonaValue::Age { age }) => age_lines(mode, age),
            _ => None,
        };
        stored.unwrap_or_else(|| {
            // Without a known zone the owner names it.
            let zone = TimeZone::system();
            let zone = zone.iana_name().unwrap_or_default();
            match mode {
                AgeMode::Fixed => String::new(),
                AgeMode::BirthDate => format!("\n{zone}"),
                AgeMode::Anchored => format!("\n{}\n-\n{zone}", Zoned::now().date()),
            }
        })
    }
}

fn years(line: &str) -> Option<u16> {
    line.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| line.parse::<u16>().ok())?
        .filter(|years| *years <= AGE_YEARS)
}

fn date(line: &str) -> Option<Date> {
    line.parse::<Date>()
        .ok()
        .filter(|date| date.year() >= 1 && date.to_string() == line)
}

fn zone(line: &str) -> Option<String> {
    ((1..=ZONE_BYTES).contains(&line.len()) && line.bytes().all(|byte| byte.is_ascii_graphic()))
        .then(|| line.to_owned())
}

/// Checked in a leap year, so 29 February is a possible birthday.
fn month_day(line: &str) -> Option<AssistantPersonaMonthDay> {
    let day = date(&format!("2000-{line}"))?;
    Some(AssistantPersonaMonthDay {
        month: u8::try_from(day.month()).ok()?,
        day: u8::try_from(day.day()).ok()?,
    })
}

fn leap_rule(line: Option<&str>) -> Option<AssistantPersonaLeapDay> {
    match line {
        None => Some(AssistantPersonaLeapDay::default()),
        Some("02-28") => Some(AssistantPersonaLeapDay::February28),
        Some("03-01") => Some(AssistantPersonaLeapDay::March1),
        Some(_) => None,
    }
}

const fn leap_text(rule: AssistantPersonaLeapDay) -> &'static str {
    match rule {
        AssistantPersonaLeapDay::February28 => "02-28",
        AssistantPersonaLeapDay::March1 => "03-01",
    }
}

fn parse_age(mode: AgeMode, text: &str) -> Option<AssistantPersonaAge> {
    let mut lines = text.trim().lines().map(str::trim);
    let age = match mode {
        AgeMode::Fixed => AssistantPersonaAge::Fixed {
            years: years(lines.next()?)?,
        },
        AgeMode::BirthDate => AssistantPersonaAge::BirthDate {
            birth_date: date(lines.next()?)?,
            time_zone: zone(lines.next()?)?,
            leap_day: leap_rule(lines.next())?,
        },
        AgeMode::Anchored => AssistantPersonaAge::Anchored {
            years: years(lines.next()?)?,
            as_of_local_date: date(lines.next()?)?,
            birthday: match lines.next()? {
                "-" => None,
                line => Some(month_day(line)?),
            },
            time_zone: zone(lines.next()?)?,
            leap_day: leap_rule(lines.next())?,
        },
    };
    lines.next().is_none().then_some(age)
}

fn birthday_text(day: &AssistantPersonaMonthDay) -> String {
    format!("{:02}-{:02}", day.month, day.day)
}

/// The stored age as it opens in the editor. None for another mode.
fn age_lines(mode: AgeMode, age: &AssistantPersonaAge) -> Option<String> {
    match (mode, age) {
        (AgeMode::Fixed, AssistantPersonaAge::Fixed { years }) => Some(years.to_string()),
        (
            AgeMode::BirthDate,
            AssistantPersonaAge::BirthDate {
                birth_date,
                time_zone,
                leap_day,
            },
        ) => Some(format!(
            "{birth_date}\n{time_zone}\n{}",
            leap_text(*leap_day)
        )),
        (
            AgeMode::Anchored,
            AssistantPersonaAge::Anchored {
                years,
                as_of_local_date,
                birthday,
                time_zone,
                leap_day,
            },
        ) => Some(format!(
            "{years}\n{as_of_local_date}\n{}\n{time_zone}\n{}",
            birthday
                .as_ref()
                .map_or_else(|| "-".to_owned(), birthday_text),
            leap_text(*leap_day)
        )),
        _ => None,
    }
}

/// What one typed entry belongs to.
#[derive(Clone)]
pub enum Target {
    /// A text or a list of the draft.
    Value {
        draft: Box<Draft>,
        field: AssistantPersonaField,
    },
    Age {
        draft: Box<Draft>,
        mode: AgeMode,
    },
    /// The file of one document of an import.
    Path {
        form: Box<ImportForm>,
        document: AssistantPersonaDocument,
    },
    /// The new file of an export.
    Export,
}

/// Local editor for one entry. It returns to the draft or the import form, or
/// asks for the export. It never confirms a change.
#[derive(Clone)]
pub struct Input {
    target: Target,
    /// The text at the start. A draft stays as it is while it is unchanged.
    opened: Option<Zeroizing<String>>,
}

impl Input {
    #[must_use]
    pub const fn new(target: Target) -> Self {
        Self {
            target,
            opened: None,
        }
    }

    const fn multiline(&self) -> bool {
        match &self.target {
            Target::Value { field, .. } => matches!(kind(*field), Kind::Labels),
            Target::Age { mode, .. } => !matches!(mode, AgeMode::Fixed),
            Target::Path { .. } | Target::Export => false,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        if self.multiline() {
            tr(
                "uia_persona_editor.input_lines",
                "Enter Accept · Ctrl+J New line",
            )
        } else {
            tr(
                "uia_persona_editor.input_line",
                "Single line · Enter Accept",
            )
        }
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match &self.target {
            Target::Value { field, .. } if matches!(kind(*field), Kind::Labels) => {
                LABELS * (LABEL_CHARS * CHAR_BYTES + 1)
            }
            Target::Value { field, .. } => text_chars(*field) * CHAR_BYTES,
            Target::Age { .. } => ZONE_BYTES + 64,
            Target::Path { .. } | Target::Export => PATH_BYTES,
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        let (name, text) = match &self.target {
            Target::Value { draft, field } => (tr_text(field_text(*field)), draft.text(*field)),
            Target::Age { draft, mode } => (
                tr_text(field_text(AssistantPersonaField::Age)),
                draft.age_text(*mode),
            ),
            Target::Path { form, document } => (
                tr_text(document_text(*document)),
                form.path(*document).to_owned(),
            ),
            Target::Export => (
                tr("uia_persona_editor.export", "Export to a file"),
                String::new(),
            ),
        };
        *draft = Zeroizing::new(text);
        self.opened = Some(draft.clone());
        format!("{name}\n{}", tr_text(self.hint()))
    }

    const fn hint(&self) -> (&'static str, &'static str) {
        match &self.target {
            Target::Value { field, .. } => match field {
                AssistantPersonaField::Name => ("uia_persona_editor.hint_name", "1–80 characters"),
                AssistantPersonaField::SelfDescription => (
                    "uia_persona_editor.hint_description",
                    "One line with up to 1,024 characters",
                ),
                AssistantPersonaField::Language => (
                    "uia_persona_editor.hint_language",
                    "For example de, en or auto",
                ),
                AssistantPersonaField::Pronouns
                | AssistantPersonaField::Traits
                | AssistantPersonaField::Interests => (
                    "uia_persona_editor.hint_list",
                    "One entry per line, up to 16, each with up to 96 characters",
                ),
                _ => (
                    "uia_persona_editor.hint_text",
                    "One line with up to 96 characters",
                ),
            },
            Target::Age { mode, .. } => match mode {
                AgeMode::Fixed => (
                    "uia_persona_editor.hint_age_fixed",
                    "Whole years. This age does not change by itself.",
                ),
                AgeMode::BirthDate => (
                    "uia_persona_editor.hint_age_birth",
                    "Line 1: birth date as YYYY-MM-DD. Line 2: time zone, for example Europe/Berlin. Optional line 3: 02-28 or 03-01, the day on which 29 February counts in other years.",
                ),
                AgeMode::Anchored => (
                    "uia_persona_editor.hint_age_anchored",
                    "Line 1: age in years. Line 2: the date on which it applies, as YYYY-MM-DD. Line 3: birthday as MM-DD, or - for the day in line 2. Line 4: time zone. Optional line 5: 02-28 or 03-01, the day on which 29 February counts in other years.",
                ),
            },
            Target::Path { .. } => (
                "uia_persona_editor.hint_path",
                "Path of a file on this device. An empty entry removes the file from the import.",
            ),
            Target::Export => (
                "uia_persona_editor.hint_export",
                "Path of a new file on this device. An existing file is never replaced.",
            ),
        }
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let unchanged = self
            .opened
            .as_ref()
            .is_some_and(|opened| opened.as_str() == draft);
        let action = match &self.target {
            Target::Value { draft: kept, .. } | Target::Age { draft: kept, .. } if unchanged => {
                Action::Draft(kept.clone())
            }
            Target::Value { draft: kept, field } => {
                Action::Draft(Box::new(kept.with(*field, draft)?))
            }
            Target::Age { draft: kept, mode } => {
                Action::Draft(Box::new(kept.with_age(*mode, draft)?))
            }
            Target::Path { form, document } => {
                let path = draft.trim();
                if !path.is_empty() && !plain(path, PATH_BYTES) {
                    return None;
                }
                Action::Import {
                    form: Box::new(form.as_ref().clone().with(*document, path)),
                    check: false,
                }
            }
            Target::Export => {
                let path = draft.trim();
                if !plain(path, PATH_BYTES) {
                    return None;
                }
                Action::Export { path: path.into() }
            }
        };
        Some(Command::Domain(Domain::PersonaEditor(action)))
    }
}

fn tr_text((key, english): (&str, &'static str)) -> &'static str {
    tr(key, english)
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_persona_editor.title",
        "Identity and personality",
    )
}

/// Name of a field.
#[must_use]
pub fn field(language: UiLanguage, field: AssistantPersonaField) -> &'static str {
    let (key, english) = field_text(field);
    tr_for(language, key, english)
}

const fn field_text(field: AssistantPersonaField) -> (&'static str, &'static str) {
    use AssistantPersonaField as F;
    match field {
        F::Name => ("uia_persona_editor.field_name", "Name"),
        F::SelfDescription => ("uia_persona_editor.field_description", "Self-description"),
        F::Gender => ("uia_persona_editor.field_gender", "Gender"),
        F::Pronouns => ("uia_persona_editor.field_pronouns", "Pronouns"),
        F::FormOfAddress => (
            "uia_persona_editor.field_address",
            "Form of address for the UIA",
        ),
        F::UserFormOfAddress => (
            "uia_persona_editor.field_user_address",
            "Form of address for you",
        ),
        F::Language => ("uia_persona_editor.field_language", "Language"),
        F::Age => ("uia_persona_editor.field_age", "Age"),
        F::Traits => ("uia_persona_editor.field_traits", "Traits"),
        F::Humor => ("uia_persona_editor.field_humor", "Humor"),
        F::CommunicationStyle => (
            "uia_persona_editor.field_communication",
            "Communication style",
        ),
        F::WorkingStyle => ("uia_persona_editor.field_working", "Working style"),
        F::Interests => ("uia_persona_editor.field_interests", "Interests"),
        F::RelationshipStyle => (
            "uia_persona_editor.field_relationship",
            "Relationship style",
        ),
        F::Initiative => ("uia_persona_editor.field_initiative", "Initiative"),
        F::Anniversary => ("uia_persona_editor.field_anniversary", "Anniversary"),
    }
}

/// Where a value comes from.
#[must_use]
pub fn origin(language: UiLanguage, origin: AssistantPersonaOrigin) -> &'static str {
    use AssistantPersonaOrigin as Origin;
    let (key, english) = match origin {
        Origin::Unset => ("uia_persona_editor.origin_unset", "Not set"),
        Origin::Inherited => ("uia_persona_editor.origin_inherited", "Inherited"),
        Origin::Owner => ("uia_persona_editor.origin_owner", "Set by you"),
        Origin::Learned => ("uia_persona_editor.origin_learned", "Learned"),
    };
    tr_for(language, key, english)
}

/// What stored a revision.
#[must_use]
pub fn source(language: UiLanguage, source: AssistantPersonaSource) -> &'static str {
    use AssistantPersonaSource as Source;
    let (key, english) = match source {
        Source::Installed => (
            "uia_persona_editor.source_installed",
            "Installed definition",
        ),
        Source::OwnerEdit => ("uia_persona_editor.source_edit", "Changed by you"),
        Source::Learned => ("uia_persona_editor.source_learned", "Value learned"),
        Source::LearnedRemoved => (
            "uia_persona_editor.source_learned_removed",
            "Learned value removed",
        ),
        Source::Restore => ("uia_persona_editor.source_restore", "Restored"),
        Source::Import => ("uia_persona_editor.source_import", "Imported"),
        Source::Unknown => ("uia_persona_editor.source_unknown", "Source not recorded"),
    };
    tr_for(language, key, english)
}

/// Why the host does not store it. Nothing was changed.
#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantPersonaRefusal) -> &'static str {
    use AssistantPersonaRefusal as Refusal;
    let (key, english) = match reason {
        Refusal::InvalidValue => (
            "uia_persona_editor.refused_value",
            "This value is not allowed.",
        ),
        Refusal::PrivateData => (
            "uia_persona_editor.refused_private",
            "The text looks like private data, for example a password or a key.",
        ),
        Refusal::LooksLikeInstruction => (
            "uia_persona_editor.refused_instruction",
            "The text looks like an instruction. Only descriptions are possible here.",
        ),
        Refusal::AgeOutsideCalendar => (
            "uia_persona_editor.refused_age",
            "This age does not fit the calendar.",
        ),
        Refusal::UnsupportedImport => (
            "uia_persona_editor.refused_import",
            "The import has no supported field, or it uses an unknown key or version.",
        ),
        Refusal::NotSupported => (
            "uia_persona_editor.refused_not_supported",
            "The server does not support this change.",
        ),
        Refusal::TooLarge => (
            "uia_persona_editor.refused_size",
            "The values are too long in total.",
        ),
    };
    tr_for(language, key, english)
}

/// Name of a field that can be learned.
#[must_use]
pub fn learned_field(language: UiLanguage, learned: AssistantLearnedField) -> &'static str {
    field(
        language,
        match learned {
            AssistantLearnedField::CommunicationStyle => AssistantPersonaField::CommunicationStyle,
            AssistantLearnedField::Interests => AssistantPersonaField::Interests,
            AssistantLearnedField::SelfDescription => AssistantPersonaField::SelfDescription,
            AssistantLearnedField::WorkingStyle => AssistantPersonaField::WorkingStyle,
        },
    )
}

/// A rule for learning in words. It names every automatic field.
#[must_use]
pub fn learning_rule(language: UiLanguage, rule: &AssistantPersonaLearning) -> String {
    match rule.mode {
        AssistantPersonaLearningMode::Off => {
            tr_for(language, "uia_persona_editor.learning_off", "off").into()
        }
        AssistantPersonaLearningMode::Proposals => tr_for(
            language,
            "uia_persona_editor.learning_proposals",
            "proposals, every change waits for you",
        )
        .into(),
        AssistantPersonaLearningMode::Automatic => {
            let fields: Vec<_> = rule
                .automatic_fields
                .iter()
                .map(|field| learned_field(language, *field))
                .collect();
            tr_args_for(
                language,
                "uia_persona_editor.learning_automatic",
                "automatic for: {fields}",
                &[("fields", &fields.join(", "))],
            )
        }
    }
}

#[must_use]
pub fn learned_value(language: UiLanguage, value: AssistantLearnedValue) -> &'static str {
    use AssistantLearnedValue as Value;
    let (key, english) = match value {
        Value::Concise => ("uia_persona_editor.learned_concise", "concise"),
        Value::Detailed => ("uia_persona_editor.learned_detailed", "detailed"),
        Value::Conversational => (
            "uia_persona_editor.learned_conversational",
            "conversational",
        ),
        Value::Formal => ("uia_persona_editor.learned_formal", "formal"),
        Value::Music => ("uia_persona_editor.learned_music", "music"),
        Value::Science => ("uia_persona_editor.learned_science", "science"),
        Value::Literature => ("uia_persona_editor.learned_literature", "literature"),
        Value::Art => ("uia_persona_editor.learned_art", "art"),
        Value::VerifiedCheckpoint => (
            "uia_persona_editor.learned_checkpoint",
            "works with checked intermediate results",
        ),
        Value::EvidenceFirst => (
            "uia_persona_editor.learned_evidence",
            "looks for evidence first",
        ),
        Value::AttemptAware => (
            "uia_persona_editor.learned_attempts",
            "takes earlier attempts into account",
        ),
    };
    tr_for(language, key, english)
}

/// Where a learned value applies.
#[must_use]
pub fn learned_scope(language: UiLanguage, scope: AssistantLearningScope) -> &'static str {
    use AssistantLearningScope as Scope;
    let (key, english) = match scope {
        Scope::Instance => ("uia_persona_editor.scope_all", "everywhere"),
        Scope::Converse => ("uia_persona_editor.scope_converse", "in conversations"),
        Scope::Explain => ("uia_persona_editor.scope_explain", "in explanations"),
        Scope::ExploreIdea => ("uia_persona_editor.scope_explore", "when exploring ideas"),
        Scope::Draft => ("uia_persona_editor.scope_draft", "in drafts"),
        Scope::Plan => ("uia_persona_editor.scope_plan", "in plans"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn document(language: UiLanguage, document: AssistantPersonaDocument) -> &'static str {
    let (key, english) = document_text(document);
    tr_for(language, key, english)
}

const fn document_text(document: AssistantPersonaDocument) -> (&'static str, &'static str) {
    match document {
        AssistantPersonaDocument::Identity => (
            "uia_persona_editor.document_identity",
            "Document about the identity",
        ),
        AssistantPersonaDocument::Personality => (
            "uia_persona_editor.document_personality",
            "Document about the personality",
        ),
        AssistantPersonaDocument::User => {
            ("uia_persona_editor.document_user", "Document about you")
        }
        AssistantPersonaDocument::Toml => {
            ("uia_persona_editor.document_toml", "Exported TOML file")
        }
    }
}

#[must_use]
pub fn initiative(language: UiLanguage, initiative: AssistantPersonaInitiative) -> &'static str {
    let (key, english) = match initiative {
        AssistantPersonaInitiative::Reactive => (
            "uia_persona_editor.initiative_reactive",
            "Waits for your request",
        ),
        AssistantPersonaInitiative::Proactive => (
            "uia_persona_editor.initiative_proactive",
            "Makes suggestions of its own",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn leap_day(language: UiLanguage, rule: AssistantPersonaLeapDay) -> &'static str {
    let (key, english) = match rule {
        AssistantPersonaLeapDay::February28 => (
            "uia_persona_editor.leap_february",
            "29 February counts on 28 February",
        ),
        AssistantPersonaLeapDay::March1 => (
            "uia_persona_editor.leap_march",
            "29 February counts on 1 March",
        ),
    };
    tr_for(language, key, english)
}

/// Only a wish. It schedules nothing.
#[must_use]
pub fn anniversary(language: UiLanguage, wish: AssistantPersonaAnniversary) -> &'static str {
    let (key, english) = match wish {
        AssistantPersonaAnniversary::Off => ("uia_persona_editor.anniversary_off", "No notice"),
        AssistantPersonaAnniversary::Notify => (
            "uia_persona_editor.anniversary_notify",
            "A notice is wanted. You still approve its schedule separately.",
        ),
    };
    tr_for(language, key, english)
}

/// The whole value in words, so that any two different values look different.
#[must_use]
pub fn value_text(language: UiLanguage, value: &AssistantPersonaValue) -> String {
    match value {
        AssistantPersonaValue::Text { text } => text.clone(),
        AssistantPersonaValue::Labels { labels } if labels.is_empty() => tr_for(
            language,
            "uia_persona_editor.list_empty",
            "Empty on purpose",
        )
        .into(),
        // An entry can contain a comma itself.
        AssistantPersonaValue::Labels { labels } => labels.join(" · "),
        AssistantPersonaValue::Age { age } => age_value(language, age),
        AssistantPersonaValue::Initiative { initiative: value } => {
            initiative(language, *value).into()
        }
        AssistantPersonaValue::Anniversary { anniversary: value } => {
            anniversary(language, *value).into()
        }
    }
}

fn age_value(language: UiLanguage, age: &AssistantPersonaAge) -> String {
    match age {
        AssistantPersonaAge::Unspecified {} => {
            tr_for(language, "uia_persona_editor.age_none", "No age").into()
        }
        AssistantPersonaAge::Fixed { years } => tr_args_for(
            language,
            "uia_persona_editor.age_fixed",
            "Always {years} years",
            &[("years", &years.to_string())],
        ),
        AssistantPersonaAge::BirthDate {
            birth_date,
            time_zone,
            leap_day: rule,
        } => tr_args_for(
            language,
            "uia_persona_editor.age_birth",
            "Birth date {date} · {zone} · {leap}",
            &[
                ("date", &birth_date.to_string()),
                ("zone", time_zone),
                ("leap", leap_day(language, *rule)),
            ],
        ),
        AssistantPersonaAge::Anchored {
            years,
            as_of_local_date,
            birthday,
            time_zone,
            leap_day: rule,
        } => {
            let birthday = birthday.as_ref().map_or_else(
                || {
                    tr_for(
                        language,
                        "uia_persona_editor.age_same_day",
                        "same day of the year",
                    )
                    .to_owned()
                },
                birthday_text,
            );
            tr_args_for(
                language,
                "uia_persona_editor.age_anchored",
                "{years} years on {date} · birthday: {birthday} · {zone} · {leap}",
                &[
                    ("years", &years.to_string()),
                    ("date", &as_of_local_date.to_string()),
                    ("birthday", &birthday),
                    ("zone", time_zone),
                    ("leap", leap_day(language, *rule)),
                ],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AssistantPersonaField as F;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const FIELDS: [F; 16] = [
        F::Name,
        F::SelfDescription,
        F::Gender,
        F::Pronouns,
        F::FormOfAddress,
        F::UserFormOfAddress,
        F::Language,
        F::Age,
        F::Traits,
        F::Humor,
        F::CommunicationStyle,
        F::WorkingStyle,
        F::Interests,
        F::RelationshipStyle,
        F::Initiative,
        F::Anniversary,
    ];

    fn row(
        field: F,
        language: Option<&str>,
        value: Option<AssistantPersonaValue>,
    ) -> AssistantPersonaFieldRow {
        AssistantPersonaFieldRow {
            field,
            language: language.map(str::to_owned),
            origin: if value.is_some() {
                AssistantPersonaOrigin::Owner
            } else {
                AssistantPersonaOrigin::Unset
            },
            value,
        }
    }

    fn labels(values: &[&str]) -> AssistantPersonaValue {
        AssistantPersonaValue::Labels {
            labels: values.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    fn draft() -> Draft {
        Draft::new(
            "owner".into(),
            4,
            vec![
                row(
                    F::Name,
                    None,
                    Some(AssistantPersonaValue::Text {
                        text: "Mira".into(),
                    }),
                ),
                row(F::Pronouns, Some("de"), Some(labels(&["sie"]))),
                row(F::Pronouns, None, None),
                row(F::Age, None, None),
            ],
        )
    }

    fn returned(command: Option<Command>) -> Option<Draft> {
        match command {
            Some(Command::Domain(Domain::PersonaEditor(Action::Draft(draft)))) => Some(*draft),
            _ => None,
        }
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_of_the_host_is_translated() {
        use AssistantLearnedValue as Learned;
        use AssistantLearningScope as Scope;
        use AssistantPersonaDocument as Document;
        use AssistantPersonaOrigin as Origin;
        use AssistantPersonaRefusal as Refusal;
        use AssistantPersonaSource as Source;
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend(
                [
                    Origin::Unset,
                    Origin::Inherited,
                    Origin::Owner,
                    Origin::Learned,
                ]
                .map(|item| origin(language, item)),
            );
            words.extend(
                [
                    Source::Installed,
                    Source::OwnerEdit,
                    Source::Learned,
                    Source::LearnedRemoved,
                    Source::Restore,
                    Source::Import,
                    Source::Unknown,
                ]
                .map(|item| source(language, item)),
            );
            words.extend(
                [
                    Refusal::InvalidValue,
                    Refusal::PrivateData,
                    Refusal::LooksLikeInstruction,
                    Refusal::AgeOutsideCalendar,
                    Refusal::UnsupportedImport,
                    Refusal::NotSupported,
                    Refusal::TooLarge,
                ]
                .map(|item| refusal(language, item)),
            );
            words.extend(
                [
                    Learned::Concise,
                    Learned::Detailed,
                    Learned::Conversational,
                    Learned::Music,
                    Learned::Science,
                    Learned::Literature,
                    Learned::Art,
                    Learned::VerifiedCheckpoint,
                    Learned::EvidenceFirst,
                    Learned::AttemptAware,
                ]
                .map(|item| learned_value(language, item)),
            );
            words.extend(
                [
                    Scope::Instance,
                    Scope::Converse,
                    Scope::Explain,
                    Scope::ExploreIdea,
                    Scope::Draft,
                    Scope::Plan,
                ]
                .map(|item| learned_scope(language, item)),
            );
            words.extend(
                [
                    Document::Identity,
                    Document::Personality,
                    Document::User,
                    Document::Toml,
                ]
                .map(|item| document(language, item)),
            );
            words.extend(
                [
                    AssistantPersonaInitiative::Reactive,
                    AssistantPersonaInitiative::Proactive,
                ]
                .map(|item| initiative(language, item)),
            );
            words.extend(
                [
                    AssistantPersonaLeapDay::February28,
                    AssistantPersonaLeapDay::March1,
                ]
                .map(|item| leap_day(language, item)),
            );
            words.extend(
                [
                    AssistantPersonaAnniversary::Off,
                    AssistantPersonaAnniversary::Notify,
                ]
                .map(|item| anniversary(language, item)),
            );
            words
        };
        let english = words(UiLanguage::English);
        for language in [UiLanguage::German, UiLanguage::Japanese] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
        // Some names and "formal" are the same word in German.
        for item in FIELDS {
            assert_ne!(
                field(UiLanguage::English, item),
                field(UiLanguage::Japanese, item),
                "{item:?}"
            );
        }
        assert_ne!(
            learned_value(UiLanguage::English, Learned::Formal),
            learned_value(UiLanguage::Japanese, Learned::Formal)
        );
    }

    #[test]
    fn texts_and_lists_round_trip_and_refuse_what_does_not_fit() -> TestResult {
        let draft = draft();
        for (field, text) in [
            (F::Name, "Sol"),
            (F::SelfDescription, "Calm and curious"),
            (F::Humor, "Dry"),
            (F::Pronouns, "she\nher"),
            (F::Traits, "calm"),
        ] {
            let mut input = Input::new(Target::Value {
                draft: Box::new(draft.clone()),
                field,
            });
            assert!(text.len() <= input.limit());
            let changed = returned(input.finish(text)).ok_or("draft")?;
            assert_eq!(changed.edits.len(), 1);
            assert_eq!(changed.expected, 4);
            // The changed entry opens again as it was typed.
            input = Input::new(Target::Value {
                draft: Box::new(changed),
                field,
            });
            let mut opened = Zeroizing::default();
            let _ = input.open(&mut opened);
            assert_eq!(opened.as_str(), text);
        }
        for (field, text) in [
            (F::Name, String::new()),
            (F::Name, "x".repeat(81)),
            (F::Name, "two\nlines".into()),
            (F::Humor, "x".repeat(97)),
            (F::SelfDescription, "x".repeat(1025)),
            (F::Traits, String::new()),
            (F::Traits, "same\nsame".into()),
            (F::Traits, "a\tb".into()),
            (F::Traits, "x".repeat(97)),
            (
                F::Traits,
                (0..17)
                    .map(|index| index.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            // These have choices or an editor of their own.
            (F::Age, "30".into()),
            (F::Initiative, "proactive".into()),
            (F::Anniversary, "off".into()),
        ] {
            assert!(draft.with(field, &text).is_none(), "{field:?}");
        }
        Ok(())
    }

    #[test]
    fn every_age_mode_round_trips_and_refuses_wrong_lines() -> TestResult {
        let draft = draft();
        for (mode, text) in [
            (AgeMode::Fixed, "30"),
            (AgeMode::BirthDate, "1996-02-29\nEurope/Berlin\n03-01"),
            (AgeMode::Anchored, "30\n2026-01-02\n-\nEurope/Berlin\n02-28"),
            (AgeMode::Anchored, "30\n2026-01-02\n02-29\nUTC\n03-01"),
        ] {
            let mut input = Input::new(Target::Age {
                draft: Box::new(draft.clone()),
                mode,
            });
            assert!(text.len() <= input.limit());
            let changed = returned(input.finish(text)).ok_or("age")?;
            input = Input::new(Target::Age {
                draft: Box::new(changed),
                mode,
            });
            let mut opened = Zeroizing::default();
            let _ = input.open(&mut opened);
            assert_eq!(opened.as_str(), text);
        }
        assert!(matches!(
            parse_age(AgeMode::BirthDate, "1996-02-29\nUTC"),
            Some(AssistantPersonaAge::BirthDate {
                leap_day: AssistantPersonaLeapDay::February28,
                ..
            })
        ));
        for (mode, text) in [
            (AgeMode::Fixed, ""),
            (AgeMode::Fixed, "10000"),
            (AgeMode::Fixed, "+3"),
            (AgeMode::Fixed, "3\n4"),
            (AgeMode::BirthDate, "1996-02-30\nUTC"),
            (AgeMode::BirthDate, "29.02.1996\nUTC"),
            (AgeMode::BirthDate, "1996-02-29"),
            (AgeMode::BirthDate, "1996-02-29\nEurope Berlin"),
            (AgeMode::BirthDate, "1996-02-29\nUTC\n02-29"),
            (AgeMode::BirthDate, "1996-02-29\nUTC\n03-01\nmore"),
            (AgeMode::Anchored, "30\n2026-01-02\nUTC"),
            (AgeMode::Anchored, "30\n2026-01-02\n13-01\nUTC"),
        ] {
            assert!(draft.with_age(mode, text).is_none(), "{mode:?} {text}");
        }
        Ok(())
    }

    #[test]
    fn a_language_row_is_never_the_general_value() {
        let draft = draft();
        assert!(
            draft
                .row(F::Pronouns)
                .is_some_and(|row| row.value.is_none())
        );
        assert!(draft.value(F::Pronouns).is_none());
        // A field without a row is not editable, which differs from unset.
        assert!(draft.row(F::Humor).is_none());
    }

    #[test]
    fn a_later_choice_replaces_the_entry_of_the_same_field() {
        let draft = draft()
            .set(F::Pronouns, labels(&[]))
            .inherit(F::Name)
            .inherit(F::Pronouns);
        assert_eq!(draft.edits.len(), 2);
        assert!(matches!(
            draft.edit(F::Pronouns),
            Some(AssistantPersonaEdit::Inherit {})
        ));
        assert!(draft.value(F::Name).is_none());
        let draft = draft.keep(F::Name).keep(F::Pronouns);
        assert!(draft.edits.is_empty());
        assert!(draft.value(F::Name).is_some());
    }

    #[test]
    fn an_editor_never_confirms_a_change() -> TestResult {
        let form = ImportForm {
            owner: "owner".into(),
            expected: 4,
            toml: "/old.toml".into(),
            ..ImportForm::default()
        };
        let path = Input::new(Target::Path {
            form: Box::new(form),
            document: AssistantPersonaDocument::Toml,
        });
        for (text, stored) in [("/new.toml", "/new.toml"), ("", "")] {
            assert!(matches!(
                path.finish(text),
                Some(Command::Domain(Domain::PersonaEditor(Action::Import {
                    form,
                    check: false,
                }))) if form.toml == stored && form.expected == 4
            ));
        }
        let export = Input::new(Target::Export);
        assert!(matches!(
            export.finish(" /tmp/persona.toml "),
            Some(Command::Domain(Domain::PersonaEditor(Action::Export { path })))
                if path == "/tmp/persona.toml"
        ));
        assert!(export.finish(" ").is_none());
        // Opening an entry and leaving it as it is changes nothing.
        for target in [
            Target::Value {
                draft: Box::new(draft()),
                field: F::Pronouns,
            },
            Target::Age {
                draft: Box::new(draft()),
                mode: AgeMode::Anchored,
            },
        ] {
            let mut input = Input::new(target);
            let mut text = Zeroizing::default();
            let _ = input.open(&mut text);
            let kept = returned(input.finish(&text)).ok_or("draft")?;
            assert!(kept.edits.is_empty());
        }
        Ok(())
    }

    #[test]
    fn different_values_look_different() -> TestResult {
        let language = UiLanguage::English;
        let empty = value_text(language, &labels(&[]));
        assert!(!empty.is_empty());
        assert_ne!(empty, origin(language, AssistantPersonaOrigin::Unset));
        let mut texts = Vec::new();
        for (mode, text) in [
            (AgeMode::BirthDate, "1996-02-29\nUTC\n02-28"),
            (AgeMode::BirthDate, "1996-02-29\nUTC\n03-01"),
            (AgeMode::Anchored, "30\n2026-01-02\n-\nUTC"),
            (AgeMode::Anchored, "30\n2026-01-02\n01-03\nUTC"),
            (AgeMode::Fixed, "30"),
        ] {
            let age = parse_age(mode, text).ok_or("age")?;
            texts.push(value_text(language, &AssistantPersonaValue::Age { age }));
        }
        for (index, text) in texts.iter().enumerate() {
            assert!(!texts[..index].contains(text), "{text}");
        }
        Ok(())
    }

    #[test]
    fn a_learning_rule_names_every_automatic_field() {
        use AssistantPersonaLearningMode as Mode;
        let rule = |mode, automatic_fields| AssistantPersonaLearning {
            mode,
            automatic_fields,
        };
        let fields = vec![
            AssistantLearnedField::CommunicationStyle,
            AssistantLearnedField::Interests,
        ];
        assert_eq!(
            learning_rule(UiLanguage::English, &rule(Mode::Automatic, fields.clone())),
            "automatic for: Communication style, Interests"
        );
        for rule in [
            rule(Mode::Off, Vec::new()),
            rule(Mode::Proposals, Vec::new()),
            rule(Mode::Automatic, fields),
        ] {
            let english = learning_rule(UiLanguage::English, &rule);
            for language in [UiLanguage::German, UiLanguage::Japanese] {
                assert_ne!(learning_rule(language, &rule), english);
            }
        }
    }
}
