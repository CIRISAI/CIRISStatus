//! Real, in-memory persist nodes for the tests: really signed rows through the
//! production doors. A mocked directory would only test the mock.

use std::sync::Arc;

use ciris_server::ciris_persist::ask::produce::Pen;
use ciris_server::ciris_persist::federation::edition2::emit::key_record_draft;
use ciris_server::ciris_persist::federation::edition2::produce::{
    composite_public_key, signer_identity,
};
use ciris_server::ciris_persist::prelude::{Engine, LocalSigner, LocalSignerConfig};

pub fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).expect("after 1970")
}

/// One key: its own in-memory engine, its pen, and its signed key record.
pub struct Party {
    pub engine: Arc<Engine>,
    pub pen: Pen,
    record: Vec<u8>,
}

impl Party {
    /// A key whose record nobody holds yet, its own node included.
    pub async fn new(seed: u8, identity: &str) -> Party {
        static CTR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ciris-status-key-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("seed dir");
        let (ed, pqc) = (dir.join("ed.seed"), dir.join("pqc.seed"));
        std::fs::write(&ed, [seed; 32]).expect("ed seed");
        std::fs::write(&pqc, [seed ^ 0xFF; 32]).expect("pqc seed");
        let signer = Arc::new(
            LocalSigner::from_config(&LocalSignerConfig {
                key_id: format!("status-test-{seed}"),
                key_path: ed,
                pqc_key_id: Some(format!("status-test-{seed}-pqc")),
                pqc_key_path: Some(pqc),
            })
            .expect("LocalSigner"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(
            Engine::with_signer(signer.clone(), "sqlite::memory:")
                .await
                .expect("engine"),
        );
        let (kid, iss) = signer_identity(&signer).await.expect("identity");
        let key = composite_public_key(&signer).await.expect("public key");
        // Dated an hour back, so it covers every instant a test states.
        let from = now_ms() - 3_600_000;
        let draft = key_record_draft(&key, &[identity], from, Some(from + 30 * 86_400_000), None)
            .expect("key record");
        let record = engine.sign_draft(&draft).await.expect("sign key record");
        Party {
            engine,
            pen: Pen { kid, iss },
            record,
        }
    }

    /// A node with its own key registered, as `serve_with_adapter` does at boot.
    pub async fn node(seed: u8) -> Party {
        let p = Party::new(seed, "node").await;
        p.introduce_to(&p).await;
        p
    }

    /// Put this key's record in `holder`'s corpus.
    pub async fn introduce_to(&self, holder: &Party) {
        holder
            .engine
            .put_edition2_statement(&self.record, None)
            .await
            .expect("key record admitted");
    }
}
