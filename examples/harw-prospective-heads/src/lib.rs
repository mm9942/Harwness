//! In-memory synthetic experiment. All outputs are optional hints.
#![forbid(unsafe_code)]

pub mod evaluator;
mod fixture;
mod recipe;

use recipe::Head;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    Answer,
    Read,
    Search,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tool {
    Open,
    Find,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Correction {
    Harwness,
    HarwBrowse,
}

/// Supplied by the caller for each request. An empty set suppresses every hint.
#[derive(Clone, Copy, Debug, Default)]
pub struct Eligible {
    pub open: bool,
    pub find: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Asr {
    #[default]
    Api,
    LocalOssOptIn,
}

/// Rust registry contract. Changing features, labels or the fixture requires a new ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Profile {
    pub id: &'static str,
    pub labels: &'static [&'static str],
    pub threshold_per_mille: Option<u16>,
}

#[derive(Default)]
pub struct Registry {
    intent: Head<Intent>,
    tool: Head<Tool>,
    correction: Head<Correction>,
}

impl Registry {
    /// Explicit opt-in. Fit and calibrate from built-in synthetic rows only.
    pub fn synthetic() -> Self {
        recipe::fit()
    }

    pub fn profiles(&self) -> [Profile; 3] {
        [
            Profile {
                id: "harw.synthetic.notes.intent/v1",
                labels: &["answer", "read", "search"],
                threshold_per_mille: self.intent.threshold,
            },
            Profile {
                id: "harw.synthetic.notes.tool/v1",
                labels: &["open", "find"],
                threshold_per_mille: self.tool.threshold,
            },
            Profile {
                id: "harw.synthetic.product.correction/v1",
                labels: &["Harwness", "HarwBrowse"],
                threshold_per_mille: self.correction.threshold,
            },
        ]
    }

    pub fn intent(&self, request: &str) -> Option<Intent> {
        self.intent.predict(request)
    }

    /// Require a direct command, matching head outputs and live eligibility.
    /// Rejection cannot redirect a request to another available tool.
    pub fn tool(&self, request: &str, eligible: Eligible) -> Option<Tool> {
        let intent = self.intent(request)?;
        let mut words = request.split_whitespace();
        let first = words.next()?.to_lowercase();
        let verbs = ["lies", "öffne", "suche", "finde"];
        if !verbs.contains(&first.as_str())
            || words.any(|word| verbs.contains(&word.to_lowercase().as_str()))
        {
            return None;
        }
        match (intent, self.tool.predict(request)?) {
            (Intent::Read, Tool::Open) if eligible.open => Some(Tool::Open),
            (Intent::Search, Tool::Find) if eligible.find => Some(Tool::Find),
            _ => None,
        }
    }

    /// A caller-selected, isolated product span after ASR. No transcript mutation.
    pub fn correction(&self, span: &str) -> Option<Correction> {
        self.correction.predict(span)
    }
}

#[cfg(test)]
mod checks;
