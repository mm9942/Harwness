//! Independent path consumer. No Harwness workspace, model, online service or credentials.
#![forbid(unsafe_code)]
use harw_model_contract::{
    Binding, Document, Error, Gate, Input, LocalBackend, LocalEncoder, LocalReranker,
    Logits, Mode, rerank, shortlist,
    profiles::{E5_SMALL, Encoder, QWEN_RERANK},
};

struct Fixture(Binding);

impl LocalBackend for Fixture {
    fn binding(&self) -> Binding { self.0 }
    fn tokens(&self, _: Input<'_>) -> Result<usize, Error> { Ok(16) }
}

impl LocalEncoder for Fixture {
    fn pooled(&self, profile: Encoder, prepared: &str) -> Result<Vec<f32>, Error> {
        let mut row = vec![0.0; profile.full_width()];
        // A deliberate tie for both synthetic documents.
        if !(prepared.starts_with("query: ") || prepared.starts_with("passage: ")) {
            return Err(Error::InvalidInput);
        }
        row[0] = 1.0;
        Ok(row)
    }
}

impl LocalReranker for Fixture {
    fn pair_logits(&self, _: &str, _: &str, text: &str) -> Result<Logits, Error> {
        Ok(Logits { yes: if text.contains("14 days") { 1.0 } else { -1.0 }, no: 0.0 })
    }
}

fn main() -> Result<(), Error> {
    // Marker bytes identify the synthetic fixtures only.
    let enc = Fixture(Binding {
        source: E5_SMALL, artifact_set: [1; 32], mode: Mode::SyntheticLocal,
    });
    let cross = Fixture(Binding {
        source: QWEN_RERANK, artifact_set: [2; 32], mode: Mode::SyntheticLocal,
    });
    let docs = [
        Document { id: 31, text: "Refund window closes after 14 days." },
        Document { id: 7, text: "Exchange window closes after 30 days." },
    ];
    let query = "Wie lange ist eine Erstattung möglich?";
    let current = || true; // No real data, authority or external side effects.
    let e = Gate { expected: enc.binding(), current: &current };
    let r = Gate { expected: cross.binding(), current: &current };
    let first = shortlist(&e, &enc, Encoder::E5Small, query, &docs)?;
    let second = rerank(&r, &cross, query, &docs, &first)?;
    let ids = |hits: &[harw_model_contract::Hit]| hits.iter().map(|x| x.id).collect::<Vec<_>>();
    println!("synthetic only, dense {:?}, reranked {:?}", ids(&first), ids(&second));
    Ok(())
}
