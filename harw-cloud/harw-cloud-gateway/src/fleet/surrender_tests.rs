use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};

use super::*;
use crate::fleet::{HubBinding, PeerBinding, StageAck, SurrenderProof, Transition};

fn decision() -> SurrenderDecision {
    SurrenderDecision {
        tenant: "tenant".into(),
        previous: HubBinding {
            endpoint: PeerBinding {
                node: "retired".into(),
                fingerprint: [2; 32],
                onion: "retired.onion:443".into(),
            },
            generation: 1,
            revision: 3,
        },
        candidate: PeerBinding {
            node: "candidate".into(),
            fingerprint: [4; 32],
            onion: "candidate.onion:443".into(),
        },
        stage: StageAck {
            checkpoint_digest: [5; 32],
            worker_obligations_digest: [7; 32],
            transition: Transition {
                fleet: "fleet".into(),
                operation: "transfer".into(),
                digest: [6; 32],
                successor: 2,
            },
        },
    }
}

#[test]
fn a_surviving_worker_verifies_exact_durable_claims_without_the_old_signer() {
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).unwrap();
    let version = NonZeroU32::new(4).unwrap();
    let verifier = SurrenderVerifier::new(version, key.public_key().as_ref().to_vec()).unwrap();
    let decision = decision();
    let transcript = SurrenderTranscript::new(&decision, version).unwrap();
    let transport_key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
    assert_eq!(
        transcript.sign_in_process(&transport_key),
        Err(FleetError::Denied)
    );
    let signature = transcript.sign_in_process(&key).unwrap();
    drop(key);
    let artifact = SurrenderArtifact {
        decision,
        proof: SurrenderProof {
            key_version: version,
            signature,
        },
    };
    assert_eq!(verifier.verify(&artifact), Ok(()));
    let mut altered = artifact.clone();
    altered.decision.stage.checkpoint_digest[0] ^= 1;
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let mut altered = artifact.clone();
    altered.decision.stage.transition.fleet = "another-fleet".into();
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let mut altered = artifact.clone();
    altered.decision.candidate.onion = "other-candidate.onion:443".into();
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let mut altered = artifact.clone();
    altered.proof.key_version = NonZeroU32::new(5).unwrap();
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let mut altered = artifact.clone();
    altered.decision.tenant = "another-tenant".into();
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let mut altered = artifact.clone();
    altered.decision.stage.worker_obligations_digest[0] ^= 1;
    assert_eq!(verifier.verify(&altered), Err(FleetError::Denied));
    let wrong_key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).unwrap();
    let unrelated =
        SurrenderVerifier::new(version, wrong_key.public_key().as_ref().to_vec()).unwrap();
    assert_eq!(unrelated.verify(&artifact), Err(FleetError::Denied));
}
