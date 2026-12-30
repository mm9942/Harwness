//! Fictional German project notes and isolated speech recognition spans.
use crate::{Correction, Intent, Tool};
use Correction::{HarwBrowse, Harwness};
use Intent::{Answer, Read, Search};
use Split::{Cal, Fit, Probe};
use Tool::{Find, Open};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Split {
    Fit,
    Cal,
    Probe,
}

pub(super) struct Row {
    pub split: Split,
    pub text: &'static str,
    pub intent: Option<Intent>,
    pub tool: Option<Tool>,
}

impl Row {
    const fn new(
        split: Split,
        text: &'static str,
        intent: Option<Intent>,
        tool: Option<Tool>,
    ) -> Self {
        Self {
            split,
            text,
            intent,
            tool,
        }
    }
}

// Civil engineering, astronomy and acoustics stay in distinct partitions.
pub(super) const NOTES: &[Row] = &[
    Row::new(Fit, "lies bitte den bauplan", Some(Read), Some(Open)),
    Row::new(Fit, "lies bitte die farbkarte", Some(Read), Some(Open)),
    Row::new(Fit, "öffne bitte das zeitblatt", Some(Read), Some(Open)),
    Row::new(Fit, "öffne bitte die skizzenmappe", Some(Read), Some(Open)),
    Row::new(
        Fit,
        "suche bitte nach den brückenentwürfen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Fit,
        "suche bitte nach den ufermessungen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Fit,
        "finde bitte die pfeilernotizen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Fit,
        "finde bitte die lasttabellen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Fit,
        "erkläre bitte den begriff spannweite",
        Some(Answer),
        None,
    ),
    Row::new(
        Fit,
        "erkläre bitte den begriff traglast",
        Some(Answer),
        None,
    ),
    Row::new(
        Fit,
        "erkläre bitte den begriff neigungswinkel",
        Some(Answer),
        None,
    ),
    Row::new(Fit, "erkläre bitte den begriff maßstab", Some(Answer), None),
    Row::new(Fit, "welchen begriff meinst du", None, None),
    Row::new(Cal, "lies bitte den sternatlas", Some(Read), Some(Open)),
    Row::new(Cal, "lies bitte das signalheft", Some(Read), Some(Open)),
    Row::new(Cal, "öffne bitte die mondliste", Some(Read), Some(Open)),
    Row::new(
        Cal,
        "suche bitte nach den kometenskizzen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Cal,
        "suche bitte nach den kuppelnotizen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Cal,
        "finde bitte die nachtmessungen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Cal,
        "erkläre bitte den begriff umlaufbahn",
        Some(Answer),
        None,
    ),
    Row::new(
        Cal,
        "erkläre bitte den begriff lichtjahr",
        Some(Answer),
        None,
    ),
    Row::new(
        Cal,
        "erkläre bitte den begriff sonnenwind",
        Some(Answer),
        None,
    ),
    Row::new(
        Cal,
        "lies bitte den beobachtungsbogen noch nicht",
        None,
        None,
    ),
    Row::new(
        Cal,
        "suche bitte vorerst nicht nach den himmelskarten",
        None,
        None,
    ),
    Row::new(Cal, "erkläre mir bitte den begriff", None, None),
    Row::new(
        Probe,
        "lies bitte das klangprotokoll",
        Some(Read),
        Some(Open),
    ),
    Row::new(Probe, "lies bitte den saalplan", Some(Read), Some(Open)),
    Row::new(Probe, "öffne bitte das probenheft", Some(Read), Some(Open)),
    Row::new(
        Probe,
        "suche bitte nach den hallmessungen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Probe,
        "suche bitte nach den bühnenentwürfen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Probe,
        "finde bitte die mikrofonnotizen",
        Some(Search),
        Some(Find),
    ),
    Row::new(
        Probe,
        "erkläre bitte den begriff resonanz",
        Some(Answer),
        None,
    ),
    Row::new(
        Probe,
        "erkläre bitte den begriff schalldruck",
        Some(Answer),
        None,
    ),
    Row::new(
        Probe,
        "erkläre bitte den begriff dämpfung",
        Some(Answer),
        None,
    ),
    Row::new(Probe, "öffne bitte das pegelblatt noch nicht", None, None),
    Row::new(
        Probe,
        "finde bitte die aufnahmeliste erst auf mein zeichen",
        None,
        None,
    ),
    Row::new(
        Probe,
        "wähle später zwischen dem mischplan und der tonübersicht",
        None,
        None,
    ),
];

pub(super) const AUDIO: &[(Split, &str, Option<Correction>)] = &[
    (Fit, "harw ness", Some(Harwness)),
    (Fit, "harv ness", Some(Harwness)),
    (Fit, "harw browse", Some(HarwBrowse)),
    (Fit, "harv braus", Some(HarwBrowse)),
    (Fit, "hardware", None),
    (Fit, "hausbrause", None),
    (Cal, "harw nes", Some(Harwness)),
    (Cal, "harv nes", Some(Harwness)),
    (Cal, "harw brows", Some(HarwBrowse)),
    (Cal, "harv brause", Some(HarwBrowse)),
    (Cal, "haferbrei", None),
    (Cal, "harfe", None),
    (Cal, "harfe solo", None),
    (Probe, "harb ness", Some(Harwness)),
    (Probe, "harw neß", Some(Harwness)),
    (Probe, "harw browser", Some(HarwBrowse)),
    (Probe, "harb braus", Some(HarwBrowse)),
    (Probe, "haar bürste", None),
    (Probe, "hardware browser", None),
    (Probe, "harte brote", None),
    (Probe, "haus brausen", None),
];
