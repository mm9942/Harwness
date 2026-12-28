//! Reine Rangfunktionen.
//!
//! # Verantwortungsbereich
//! `rrf_fuse` ([`fuse`]), `mmr` ([`mmr`]), `collapse` ([`collapse`]),
//! `pack` ([`pack`]) und `bm25_scores` ([`bm25`]) — ohne I/O, ohne
//! Systemzeit, ohne Zufallsquelle. `pack` ist der einzige echte Vertrag
//! zwischen dem Retrieval-Teilsystem (Lens) und der Kontextmontage: AW6-07
//! prüft ausdrücklich, dass die Montage dieselbe Funktion aufruft wie Lens.
//! Zwei Teilsysteme, die dasselbe Budget unterschiedlich füllen, drifteten
//! sonst unweigerlich auseinander. `bm25_scores` ist der Knoten W9-C4
//! (F-206): die BM25-Formel, vorher wörtlich doppelt in
//! `harw-lens-index::Bm25Index` und `harw-knowledge::KeywordRanker`, liegt
//! ab jetzt einmal hier; siehe `bm25.rs` für die Herkunftsbegründung.
//!
//! [`occurrence::rrf_fuse_occurrences`] erhält Herkunft und Revision. Ungültige
//! Eingaben ergeben dort `None`, eine gültige leere Liste ergibt `Some(vec![])`.
//!
//! # Nebenläufigkeit
//! Alle Funktionen sind zustandslos und frei von innerer Veränderlichkeit;
//! sie sind aus jedem Thread parallel aufrufbar, solange die Eingaben nicht
//! gleichzeitig verändert werden.
//!
//! # Fehler
//! Keine — alle Funktionen sind total und geben nie `Result` zurück. Ein
//! außerhalb `[0, 1]` liegendes `lambda` in [`mmr::mmr`] wird geklemmt, ein
//! einzelner Kandidat über Budget in [`pack::pack`] wird übersprungen;
//! nichts davon ist ein Fehlerfall.
//!
//! # Stand
//! Inhalt aus Knoten **AW0-09**, nach `docs/design/build-history.md`
//! Abschnitt D, erweitert um `bm25_scores` in Knoten **W9-C4**. Siehe die
//! Moduldokumentation von [`collapse::collapse`] für eine Vertragslücke
//! gegenüber Abschnitt C (`EdgeIndex`-Methoden).
//!
//! Use [`rerank_prefix`] on a local copy before [`pack::pack`] when
//! a complete, authorized reranking response is available.
//!
//! # Examples
//! ```rust
//! use harw_lens_rank::{collapse, mmr, pack, rrf_fuse};
//! use harw_lens_types::{BudgetSpec, BytesOverFour, CollapsePolicy, EdgeIndex};
//!
//! let fused = rrf_fuse(&[], 60.0);
//! let diverse = mmr(&fused, 0.5, 10);
//! let deduped = collapse(&diverse, CollapsePolicy::ByDigest, &EdgeIndex::default());
//! let packed = pack(&deduped, &BytesOverFour, &BudgetSpec { total: 4096 });
//! assert!(packed.selected.is_empty());
//! ```

pub mod adaptive;
mod bm25;
mod collapse;
mod fuse;
mod mmr;
pub mod occurrence;
mod pack;
mod rerank;
#[cfg(test)]
mod test_support;

pub use bm25::{Bm25Params, bm25_scores};
pub use collapse::collapse;
pub use fuse::rrf_fuse;
pub use mmr::mmr;
pub use pack::pack;
pub use rerank::{MAX_RERANK_PREFIX, rerank_prefix};
