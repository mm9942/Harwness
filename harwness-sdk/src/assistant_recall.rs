//! Remembered facts the owner attaches to one message. The selection only
//! writes the directive the host already understands. It grants nothing: the
//! host checks the inference grant of every named fact again.

use std::fmt;

use harw_protocol::uia::{AssistantMemoryRow, MAX_ASSISTANT_SUBMIT_TEXT_BYTES};

/// Most facts one message can name. The host refuses more.
pub const MAX_ASSISTANT_RECALL_FACTS: usize = 8;

/// Always the plain form. The `+persona` form fails the whole message on a
/// host without a Persona approval.
const DIRECTIVE: &str = "/recall-spaces";
const PERSONA_DIRECTIVE: &str = "/recall-spaces+persona";

/// Why a fact or a message was refused. Names no space and no fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssistantRecallError {
    /// Project facts are read-only and never attached.
    Project,
    /// The owner has not approved this fact for the assistant's model.
    NotApproved,
    /// The space or fact has no valid name.
    Invalid,
    /// This fact is already attached, possibly with another revision.
    Duplicate,
    /// [`MAX_ASSISTANT_RECALL_FACTS`] facts are already attached.
    Full,
    /// No fact is attached or the message is blank.
    Empty,
    /// The message starts with a directive of its own.
    Directive,
    /// The message does not fit together with the names of the facts.
    TooLong,
}

impl fmt::Display for AssistantRecallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Project => "project facts cannot be attached to a message",
            Self::NotApproved => "the fact is not approved for the assistant",
            Self::Invalid => "the fact has no valid name",
            Self::Duplicate => "the fact is already attached",
            Self::Full => "no further fact can be attached",
            Self::Empty => "a message with facts needs a fact and a text",
            Self::Directive => "a message with facts cannot start with a directive",
            Self::TooLong => "the message is too long together with its facts",
        })
    }
}

impl std::error::Error for AssistantRecallError {}

/// The facts for one message, exactly as they were shown. Deliberately has no
/// Debug or Serialize implementation, because the names are private.
#[derive(Clone, Default)]
pub struct AssistantRecallSelection {
    rows: Vec<AssistantMemoryRow>,
}

impl AssistantRecallSelection {
    /// Attach one shown fact. An attached fact is never replaced.
    ///
    /// # Errors
    /// Refuses project facts, facts without an inference approval, invalid
    /// names, a fact that is already attached with any revision, and more
    /// than [`MAX_ASSISTANT_RECALL_FACTS`] facts.
    pub fn add(&mut self, row: &AssistantMemoryRow) -> Result<(), AssistantRecallError> {
        if row.project {
            return Err(AssistantRecallError::Project);
        }
        if !row.inference || row.inference_revision.is_none() {
            return Err(AssistantRecallError::NotApproved);
        }
        if !name(&row.space) || !name(&row.fact) {
            return Err(AssistantRecallError::Invalid);
        }
        if self
            .rows
            .iter()
            .any(|other| other.space == row.space && other.fact == row.fact)
        {
            return Err(AssistantRecallError::Duplicate);
        }
        if self.rows.len() >= MAX_ASSISTANT_RECALL_FACTS {
            return Err(AssistantRecallError::Full);
        }
        self.rows.push(row.clone());
        Ok(())
    }

    /// Detach the fact at this position. `None` if there is no such position.
    pub fn remove(&mut self, index: usize) -> Option<AssistantMemoryRow> {
        (index < self.rows.len()).then(|| self.rows.remove(index))
    }

    /// Detach every fact.
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Number of attached facts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no fact is attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The attached facts in the order they were added.
    #[must_use]
    pub fn rows(&self) -> &[AssistantMemoryRow] {
        &self.rows
    }

    /// Bytes of the directive in front of the text, including both spaces.
    fn prefix_bytes(&self) -> usize {
        if self.rows.is_empty() {
            return 0;
        }
        let names: usize = self
            .rows
            .iter()
            .map(|row| row.space.len() + 1 + row.fact.len())
            .sum();
        DIRECTIVE.len() + 1 + names + (self.rows.len() - 1) + 1
    }

    /// Bytes that remain for the text of the owner.
    #[must_use]
    pub fn text_limit(&self) -> usize {
        MAX_ASSISTANT_SUBMIT_TEXT_BYTES.saturating_sub(self.prefix_bytes())
    }

    /// The complete message for one submit. The text follows the directive
    /// byte for byte. The result is private, so callers wrap it in
    /// `Zeroizing` at once.
    ///
    /// # Errors
    /// Refuses an empty selection, a blank text, a text that starts with a
    /// slash and a message over [`MAX_ASSISTANT_SUBMIT_TEXT_BYTES`].
    pub fn compose(&self, text: &str) -> Result<String, AssistantRecallError> {
        if self.rows.is_empty() || text.trim().is_empty() {
            return Err(AssistantRecallError::Empty);
        }
        if text.trim_start().starts_with('/') {
            return Err(AssistantRecallError::Directive);
        }
        if text.len() > self.text_limit() {
            return Err(AssistantRecallError::TooLong);
        }
        // A growing buffer would leave copies of the text behind.
        let mut message = String::with_capacity(self.prefix_bytes() + text.len());
        message.push_str(DIRECTIVE);
        for (index, row) in self.rows.iter().enumerate() {
            message.push(if index == 0 { ' ' } else { ',' });
            message.push_str(&row.space);
            message.push(':');
            message.push_str(&row.fact);
        }
        message.push(' ');
        message.push_str(text);
        Ok(message)
    }

    /// Whether the fact is still the one the owner saw and still approved.
    /// The times and revisions of the grants also tell a deleted and newly
    /// created fact apart.
    #[must_use]
    pub fn unchanged(shown: &AssistantMemoryRow, current: &AssistantMemoryRow) -> bool {
        !shown.project
            && !current.project
            && current.inference
            && shown.inference_revision == current.inference_revision
            && shown.space == current.space
            && shown.fact == current.fact
            && shown.revision == current.revision
            && shown.updated == current.updated
            && shown.read_revision == current.read_revision
    }

    /// Splits a message the host would accept into its facts and its text,
    /// for display only. `None` for every other message.
    #[must_use]
    pub fn parse_prefix(text: &str) -> Option<AssistantRecallPrefix<'_>> {
        let (directive, rest) = text.split_once(char::is_whitespace)?;
        let persona = match directive {
            DIRECTIVE => false,
            PERSONA_DIRECTIVE => true,
            _ => return None,
        };
        let (selector, text) = rest.trim_start().split_once(char::is_whitespace)?;
        if text.trim().is_empty() {
            return None;
        }
        let mut facts = Vec::new();
        for (index, item) in selector.split(',').enumerate() {
            // Repeated names count too, as on the host.
            if index >= MAX_ASSISTANT_RECALL_FACTS {
                return None;
            }
            let (space, fact) = item.split_once(':')?;
            if !name(space) || !name(fact) {
                return None;
            }
            if !facts.contains(&(space, fact)) {
                facts.push((space, fact));
            }
        }
        Some(AssistantRecallPrefix {
            facts,
            persona,
            text,
        })
    }
}

/// A message with attached facts, split for display. Private like the message.
#[derive(Clone, PartialEq, Eq)]
pub struct AssistantRecallPrefix<'a> {
    /// Space and fact of every source, without repetitions.
    pub facts: Vec<(&'a str, &'a str)>,
    /// Whether the message also asked for the Persona.
    pub persona: bool,
    /// The text of the owner without the directive.
    pub text: &'a str,
}

fn name(value: &str) -> bool {
    (1..=60).contains(&value.len())
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use AssistantRecallError as Error;
    use jiff::Timestamp;

    fn row(space: &str, fact: &str) -> AssistantMemoryRow {
        AssistantMemoryRow {
            space: space.into(),
            fact: fact.into(),
            project: false,
            revision: 3,
            updated: Timestamp::UNIX_EPOCH,
            can_save: true,
            read_revision: 5,
            inference_revision: Some(6),
            outreach_revision: None,
            inference: true,
            outreach: false,
        }
    }

    fn selection(names: &[(&str, &str)]) -> Result<AssistantRecallSelection, Error> {
        let mut selection = AssistantRecallSelection::default();
        for (space, fact) in names {
            selection.add(&row(space, fact))?;
        }
        Ok(selection)
    }

    #[test]
    fn a_message_names_its_facts_in_order_and_keeps_the_text() -> Result<(), Error> {
        let names = [("house", "food"), ("garden", "tools-2")];
        let picked = selection(&names)?;
        let text = " What fits?\n\tÜber / and,: more ";
        let message = picked.compose(text)?;
        assert_eq!(
            message,
            format!("/recall-spaces house:food,garden:tools-2 {text}")
        );
        assert_eq!(message.capacity(), message.len());
        let prefix = AssistantRecallSelection::parse_prefix(&message);
        assert!(prefix.is_some_and(|prefix| {
            prefix.facts == names && !prefix.persona && prefix.text == text
        }));
        Ok(())
    }

    #[test]
    fn eight_facts_fit_and_one_can_be_removed_again() -> Result<(), Error> {
        let mut picked = AssistantRecallSelection::default();
        assert!(picked.is_empty() && picked.remove(0).is_none());
        assert_eq!(picked.text_limit(), MAX_ASSISTANT_SUBMIT_TEXT_BYTES);
        for index in 0..MAX_ASSISTANT_RECALL_FACTS {
            picked.add(&row("house", &format!("fact-{index}")))?;
        }
        assert_eq!(picked.add(&row("house", "ninth")), Err(Error::Full));
        let mut newer = row("house", "fact-0");
        newer.revision = 4;
        assert_eq!(picked.add(&newer), Err(Error::Duplicate));
        assert_eq!(picked.rows()[0].revision, 3);
        assert!(picked.remove(8).is_none());
        assert!(picked.remove(1).is_some_and(|row| row.fact == "fact-1"));
        assert_eq!(picked.len(), 7);
        picked.add(&row("house", "ninth"))?;
        assert!(picked.rows().last().is_some_and(|row| row.fact == "ninth"));
        picked.clear();
        assert!(picked.is_empty());
        assert_eq!(picked.compose("Question"), Err(Error::Empty));
        Ok(())
    }

    #[test]
    fn only_approved_private_facts_with_a_name_are_attached() {
        let mut picked = AssistantRecallSelection::default();
        let project = AssistantMemoryRow {
            project: true,
            ..row("house", "food")
        };
        assert_eq!(picked.add(&project), Err(Error::Project));
        for refused in [
            AssistantMemoryRow {
                inference: false,
                ..row("house", "food")
            },
            AssistantMemoryRow {
                inference_revision: None,
                ..row("house", "food")
            },
        ] {
            assert_eq!(picked.add(&refused), Err(Error::NotApproved));
        }
        let long = "a".repeat(61);
        for bad in ["", "-food", "Food", "fo od", "a:b", "a,b", "ü", &long] {
            assert_eq!(picked.add(&row("house", bad)), Err(Error::Invalid));
            assert_eq!(picked.add(&row(bad, "food")), Err(Error::Invalid));
        }
        assert!(picked.is_empty());
    }

    #[test]
    fn directives_and_blank_texts_are_refused() -> Result<(), Error> {
        let picked = selection(&[("house", "food")])?;
        for text in ["/persona Question", " \n/recall food Question", "/"] {
            assert_eq!(picked.compose(text), Err(Error::Directive));
        }
        for text in ["", " \n\t"] {
            assert_eq!(picked.compose(text), Err(Error::Empty));
        }
        Ok(())
    }

    #[test]
    fn the_names_count_in_the_byte_limit() -> Result<(), Error> {
        let picked = selection(&[("house", "food"), ("a", "b")])?;
        let limit = picked.text_limit();
        assert_eq!(limit, 4096 - "/recall-spaces house:food,a:b ".len());
        let mut text = "ü".repeat(limit / 2);
        text.push_str(&"a".repeat(limit % 2));
        assert_eq!(picked.compose(&text)?.len(), 4096);
        text.push('a');
        assert_eq!(picked.compose(&text), Err(Error::TooLong));
        Ok(())
    }

    #[test]
    fn the_prefix_follows_the_grammar_of_the_host() {
        let parse = AssistantRecallSelection::parse_prefix;
        assert!(
            parse("/recall-spaces+persona \n a:b,a:b,c:d\tQuestion")
                .is_some_and(|prefix| prefix.persona
                    && prefix.facts == [("a", "b"), ("c", "d")]
                    && prefix.text == "Question")
        );
        let nine = format!("/recall-spaces {} Question", ["a:b"; 9].join(","));
        let eight = format!("/recall-spaces {} Question", ["a:b"; 8].join(","));
        assert!(parse(&eight).is_some_and(|prefix| prefix.facts.len() == 1));
        for text in [
            "Question",
            "/recall-spaces",
            "/recall-spaces a:b",
            "/recall-spaces a:b ",
            "/recall-spaces a:b  \n",
            "/recall-spacesx a:b Question",
            " /recall-spaces a:b Question",
            "/recall-spaces a Question",
            "/recall-spaces a:b, c:d",
            "/recall-spaces a:b:c Question",
            "/recall-spaces -a:b Question",
            "/recall-spaces A:b Question",
            "/recall food Question",
            "/persona Question",
            &nine,
        ] {
            assert!(parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn every_shown_detail_has_to_be_the_same() {
        let shown = row("house", "food");
        let mut same = shown.clone();
        // These two say nothing about the text or its approval.
        same.can_save = false;
        (same.outreach, same.outreach_revision) = (true, Some(9));
        assert!(AssistantRecallSelection::unchanged(&shown, &same));
        let changes: [fn(&mut AssistantMemoryRow); 9] = [
            |row| row.space.push('x'),
            |row| row.fact.push('x'),
            |row| row.project = true,
            |row| row.revision += 1,
            |row| row.updated = Timestamp::MAX,
            |row| row.read_revision += 1,
            |row| row.inference_revision = Some(7),
            |row| row.inference_revision = None,
            |row| row.inference = false,
        ];
        for change in changes {
            let mut current = shown.clone();
            change(&mut current);
            assert!(!AssistantRecallSelection::unchanged(&shown, &current));
        }
        let project = AssistantMemoryRow {
            project: true,
            ..shown
        };
        assert!(!AssistantRecallSelection::unchanged(&project, &project));
    }
}
