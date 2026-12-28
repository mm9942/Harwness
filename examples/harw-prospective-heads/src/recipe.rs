//! Nearest labelled prototype with a development-only selective threshold.
use crate::Registry;
use crate::fixture::{AUDIO, NOTES, Split};
use std::collections::BTreeSet;

type Features = BTreeSet<String>;

#[derive(Clone, Copy, Default)]
enum Input {
    #[default]
    Request,
    ProductSpan,
}

impl Input {
    fn features(self, text: &str) -> Option<Features> {
        if text.len() > 160 || !text.chars().all(|c| c.is_alphabetic() || c == ' ') {
            return None;
        }
        let lower = text.to_lowercase();
        let words: Vec<_> = lower.split_whitespace().collect();
        if words.is_empty() {
            return None;
        }
        match self {
            Self::Request => {
                if words.len() > 12
                    || words.last() == Some(&"begriff")
                    || words.iter().any(|w| {
                        matches!(
                            *w,
                            "nicht" | "kein" | "keine" | "nie" | "später" | "erst" | "oder" | "und"
                        )
                    })
                {
                    return None;
                }
                Some(words.into_iter().map(str::to_owned).collect())
            }
            Self::ProductSpan => {
                let joined = words.concat();
                if words.len() > 2
                    || !(6..=14).contains(&joined.chars().count())
                    || matches!(lower.trim(), "harwness" | "harwbrowse")
                {
                    return None;
                }
                let chars: Vec<_> = joined.chars().collect();
                Some(
                    chars
                        .windows(2)
                        .map(|w| w.iter().collect::<String>())
                        .collect(),
                )
            }
        }
    }
}

pub(super) struct Head<L> {
    input: Input,
    samples: Vec<(Features, Option<L>)>,
    pub(super) threshold: Option<u16>,
}

impl<L> Default for Head<L> {
    fn default() -> Self {
        Self {
            input: Input::Request,
            samples: Vec::new(),
            threshold: None,
        }
    }
}

impl<L: Copy + Eq> Head<L> {
    fn candidate(&self, raw: &str) -> Option<(L, u16)> {
        let x = self.input.features(raw)?;
        let mut best = None;
        let mut peak = 0;
        let mut rival = 0;
        for (reference, label) in &self.samples {
            let overlap = x.intersection(reference).count();
            let similarity = (2000 * overlap / (x.len() + reference.len())) as u16;
            if similarity > peak {
                if *label != best {
                    rival = peak;
                }
                best = *label;
                peak = similarity;
            } else if *label != best {
                rival = rival.max(similarity);
            }
        }
        // Reject ties and small gaps, including a competing abstain prototype.
        (peak - rival >= 100).then_some((best?, peak))
    }

    pub(super) fn predict(&self, raw: &str) -> Option<L> {
        let threshold = self.threshold?;
        let (label, score) = self.candidate(raw)?;
        (score >= threshold).then_some(label)
    }

    fn calibrated(
        input: Input,
        data: impl Iterator<Item = (Split, &'static str, Option<L>)>,
    ) -> Self {
        let mut samples = Vec::new();
        let mut dev = Vec::new();
        for (split, text, label) in data {
            match split {
                Split::Fit => samples.push((input.features(text).expect("valid prototype"), label)),
                Split::Cal => dev.push((text, label)),
                Split::Probe => continue,
            }
        }
        let mut head = Self {
            input,
            samples,
            threshold: None,
        };
        let scored: Vec<_> = dev
            .into_iter()
            .filter_map(|(text, expected)| {
                let (label, score) = head.candidate(text)?;
                Some((score, Some(label) == expected))
            })
            .collect();
        head.threshold = choose_threshold(&scored);
        head
    }
}

pub(super) fn choose_threshold(scored: &[(u16, bool)]) -> Option<u16> {
    // Lowest feasible grid point maximizes coverage. No admissible gate disables the head.
    (600..=1000).step_by(25).find(|&floor| {
        let mut accepted = 0;
        for &(score, correct) in scored {
            if score >= floor {
                if !correct {
                    return false;
                }
                accepted += 1;
            }
        }
        accepted >= 4
    })
}

pub(super) fn fit() -> Registry {
    Registry {
        intent: Head::calibrated(
            Input::Request,
            NOTES.iter().map(|r| (r.split, r.text, r.intent)),
        ),
        tool: Head::calibrated(
            Input::Request,
            NOTES.iter().map(|r| (r.split, r.text, r.tool)),
        ),
        correction: Head::calibrated(Input::ProductSpan, AUDIO.iter().copied()),
    }
}
