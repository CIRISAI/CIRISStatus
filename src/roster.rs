//! Flow A — read & aggregate signed `scores` → the public roster surface.
//!
//! Per `FSD/MONITORING_NODE_DESIGN.md` §2 (Flow A) / §3: read `capacity:*`
//! (per opted-in agent) from this node's OWN corpus (the rows A's
//! `consent:replication` peering replicated in, plus anything authored locally),
//! **gate by consent / access tier** (public-tier reader: surface only the
//! `public_sample` / consent projection), and project to the website roster
//! `{key_id, capacity:composite, factors?, valid_until}`.
//!
//! The public endpoints serve from an in-memory [`RosterCache`] so the request
//! path never blocks on the corpus; the StatusAdapter's `run_lifecycle` loop
//! repopulates it from the node's own corpus at `status.roster_secs`, through
//! persist's indexed read of the capacity families.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::model::{Roster, RosterEntry};

/// Process-wide roster snapshot, swapped atomically by the refresher.
#[derive(Clone)]
pub struct RosterCache {
    inner: Arc<RwLock<Roster>>,
}

fn now_z() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

impl Default for RosterCache {
    fn default() -> Self {
        RosterCache {
            inner: Arc::new(RwLock::new(Roster {
                timestamp: now_z(),
                projection: "public_sample".into(),
                agents: Vec::new(),
            })),
        }
    }
}

impl RosterCache {
    pub fn snapshot(&self) -> Roster {
        self.inner.read().expect("roster lock").clone()
    }

    pub fn replace(&self, roster: Roster) {
        *self.inner.write().expect("roster lock") = roster;
    }
}

/// The CEG capacity dimensions Flow A reads (design §1 table).
pub const CAPACITY_PREFIX: &str = "capacity:";
pub const CAPACITY_COMPOSITE: &str = "capacity:composite";
/// The substrate self-report dimensions ciris-status READS (never emits).
/// Reserved for the §3 service-health view (system:* node self-reports folded
/// alongside Flow B) — see the integration plan.
#[allow(dead_code)]
pub const SYSTEM_PREFIX: &str = "system:";

/// Strip a trailing `:vN` version segment from a CEG dimension.
///
/// Persist's `DimensionAdmissionPolicy { require_version_segment: true }`
/// (admission.rs §T3) admits *only* `scores` dimensions carrying a `:v[0-9]+`
/// segment — so the rows actually written to the corpus are
/// `capacity:composite:v1`, `capacity:core_identity:v1`, … The roster
/// projection must compare against the *unversioned* leaf, so we canonicalize
/// by dropping that trailing segment.
pub fn strip_version(dimension: &str) -> &str {
    match dimension.rsplit_once(':') {
        Some((head, tail))
            if tail.len() >= 2
                && tail.as_bytes()[0] == b'v'
                && tail[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => dimension,
    }
}

/// Is this dimension the composite (`capacity:composite`, version-insensitive)?
pub fn is_composite(dimension: &str) -> bool {
    strip_version(dimension) == CAPACITY_COMPOSITE
}

/// Map a `capacity:*` dimension to its short factor key for the roster
/// `factors` map (`capacity:core_identity` / `capacity:core_identity:v1` →
/// `core_identity`). Returns `None` for the composite (it has its own field).
pub fn factor_key(dimension: &str) -> Option<&str> {
    strip_version(dimension)
        .strip_prefix(CAPACITY_PREFIX)
        .filter(|s| *s != "composite")
}

// ─────────────────────────────────────────────────────────────────────────────
// Flow A read — REAL signed-`scores` read via this node's own corpus.
// ─────────────────────────────────────────────────────────────────────────────
pub mod read {
    use super::*;
    use anyhow::Result;

    use ciris_server::ciris_persist::ask::rows::{load_row, Loaded};
    use ciris_server::ciris_persist::ask::scoring::{capacity_rows_all, CapacityRow};
    use ciris_server::ciris_persist::federation::hard_case::ConsentState;
    use ciris_server::ciris_persist::prelude::Engine;
    use ciris_server::ciris_persist::scope::CallerScope;

    /// Read every currently-valid `capacity:*` row from this node's OWN corpus
    /// and fold it into the public roster.
    ///
    /// # What is checked here, and why it is checked here
    ///
    /// Until persist v62 one call, `list_scores("")`, did three things for us:
    /// it read as an unauthenticated caller, it skipped retracted rows, and it
    /// could only return rows whose subject had consented, because admission
    /// refused the others. Its successor `capacity_rows_all` does none of them:
    /// it returns every held row, placement and retraction undecided, and the
    /// new admission door checks that a grant is NAMED, not that it stands.
    ///
    /// This roster is served to anyone, so all three are asked explicitly, and
    /// each failure to get an answer leaves the row OUT.
    pub async fn build_roster(engine: &Engine) -> Result<Roster> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let dir = engine.federation_directory();
        let held = capacity_rows_all(dir.as_ref(), u64::try_from(now_ms).ok())
            .await
            .map_err(|e| anyhow::anyhow!("read capacity:* rows: {e}"))?;

        // (scorer, subject) → does the subject's consent stand right now?
        let mut consent: BTreeMap<(String, String), bool> = BTreeMap::new();
        let mut rows = Vec::new();
        for row in held {
            // An evidence row states no score: nothing to publish.
            if row.score.is_none() || retracted(&row) {
                continue;
            }
            if !is_public(dir.as_ref(), &row).await? {
                continue;
            }
            let pair = (row.attester_iss.clone(), row.subject.clone());
            let granted = match consent.get(&pair) {
                Some(g) => *g,
                None => {
                    let g = match engine
                        .capacity_consent(&pair.0, &pair.1, None, Some(now_ms))
                        .await
                    {
                        Ok(c) => c.stance == ConsentState::Granted,
                        Err(e) => {
                            tracing::debug!(subject = %pair.1, error = %e,
                                "Flow A: consent could not be read; agent left off the roster");
                            false
                        }
                    };
                    consent.insert(pair, g);
                    g
                }
            };
            if granted {
                rows.push(row);
            }
        }
        Ok(project_rows(rows))
    }

    /// Taken back, or replaced, by the key that signed it.
    fn retracted(row: &CapacityRow) -> bool {
        row.named_by.iter().any(|n| {
            n.signer == row.attester
                && matches!(n.row_type.as_str(), "withdraws" | "recants" | "supersedes")
        })
    }

    /// Is the row placed where an unauthenticated reader may see it?
    async fn is_public(
        dir: &dyn ciris_server::ciris_persist::federation::FederationDirectory,
        row: &CapacityRow,
    ) -> Result<bool> {
        let loaded = load_row(dir, &row.row_id)
            .await
            .map_err(|e| anyhow::anyhow!("read a capacity row's placement: {e}"))?;
        let Loaded::Row(r) = loaded else {
            return Ok(false);
        };
        Ok(r.payload
            .as_ref()
            .and_then(|p| p.get_text("cohort_scope"))
            .and_then(|v| v.as_text())
            .is_some_and(|s| CallerScope::Unauthenticated.admits(s, &row.subject, None, None)))
    }

    /// Pure projection: `capacity:*` rows, NEWEST FIRST, → roster. The newest
    /// composite and the newest of each factor win, whoever scored them
    /// (CIRISStatus#52 is the open question of keeping scorers apart).
    pub(super) fn project_rows(rows: Vec<CapacityRow>) -> Roster {
        let mut by_agent: BTreeMap<String, RosterEntry> = BTreeMap::new();
        for row in rows {
            let entry = by_agent
                .entry(row.subject.clone())
                .or_insert_with(|| RosterEntry {
                    key_id: row.subject.clone(),
                    capacity_composite: None,
                    factors: BTreeMap::new(),
                    valid_until: None,
                });
            if super::is_composite(&row.dimension) {
                if entry.capacity_composite.is_some() {
                    continue;
                }
                entry.capacity_composite = row.score;
            } else if let (Some(fk), Some(s)) = (super::factor_key(&row.dimension), row.score) {
                if entry.factors.contains_key(fk) {
                    continue;
                }
                entry.factors.insert(fk.to_owned(), s);
            }
            // The earliest expiry among the rows shown bounds the entry.
            let until = row
                .expires_at_ms
                .and_then(|ms| i64::try_from(ms).ok())
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            match (&entry.valid_until, &until) {
                (None, Some(_)) => entry.valid_until = until,
                (Some(cur), Some(new)) if new < cur => entry.valid_until = until,
                _ => {}
            }
        }

        Roster {
            timestamp: now_z(),
            projection: "public_sample".into(),
            agents: by_agent.into_values().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_key_strips_prefix_and_excludes_composite() {
        assert_eq!(factor_key("capacity:core_identity"), Some("core_identity"));
        assert_eq!(factor_key("capacity:integrity"), Some("integrity"));
        assert_eq!(factor_key("capacity:composite"), None);
        assert_eq!(factor_key("system:corpus_health"), None);
    }

    #[test]
    fn version_segment_is_stripped_for_projection() {
        // Persist admits only versioned `scores` dims (require_version_segment),
        // so the corpus rows are `capacity:composite:v1` etc. The projection
        // must canonicalize to the unversioned leaf.
        assert_eq!(strip_version("capacity:composite:v1"), "capacity:composite");
        assert_eq!(
            strip_version("capacity:core_identity:v2"),
            "capacity:core_identity"
        );
        assert_eq!(strip_version("capacity:composite"), "capacity:composite");
        assert!(is_composite("capacity:composite:v1"));
        assert!(is_composite("capacity:composite"));
        assert!(!is_composite("capacity:integrity:v1"));
        assert_eq!(
            factor_key("capacity:core_identity:v1"),
            Some("core_identity")
        );
        assert_eq!(factor_key("capacity:composite:v1"), None);
    }

    #[test]
    fn cache_default_is_empty_public_sample() {
        let c = RosterCache::default();
        let snap = c.snapshot();
        assert_eq!(snap.projection, "public_sample");
        assert!(snap.agents.is_empty());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Flow A — the roster read over REAL signed rows. A scorer and its agents each
// sign with their own key; this node only holds what they signed, as it does
// once replication has delivered it.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod flow_a_real_data {
    use super::read::build_roster;
    use crate::testkit::{now_ms, Party};

    use ciris_server::ciris_persist::ask::produce::{
        consent_row, BindingScope, ClaimScope, ConsentStatement,
    };
    use ciris_server::ciris_persist::ask::scoring::{
        capacity_score, CapacityMeasure, CapacityScore,
    };
    use ciris_server::ciris_persist::federation::edition2::names::RowId;

    const DAY_MS: u64 = 86_400_000;

    struct Fixture {
        node: Party,
        scorer: Party,
    }

    async fn fixture() -> Fixture {
        let node = Party::node(0x5A).await;
        let scorer = Party::new(0xD7, "node").await;
        scorer.introduce_to(&node).await;
        Fixture { node, scorer }
    }

    async fn agent(f: &Fixture, seed: u8) -> Party {
        let a = Party::new(seed, "agent").await;
        a.introduce_to(&f.node).await;
        a
    }

    /// The agent states `consent:state:<word>:v1`; returns the row's id.
    async fn consent(f: &Fixture, agent: &Party, word: &str) -> RowId {
        let refs = f
            .node
            .engine
            .consent_refs(&agent.pen.iss, &agent.pen.iss)
            .await
            .expect("consent refs");
        let (head, voice, prev) = (
            refs.head.map(|h| h.0),
            refs.voice.map(|h| h.0),
            refs.prev.map(|h| h.0),
        );
        let cites: Vec<[u8; 32]> = refs.cites.iter().map(|c| c.0).collect();
        let draft = consent_row(
            &agent.pen,
            &ConsentStatement {
                dimension: &format!("consent:state:{word}:v1"),
                subject: &agent.pen.iss,
                // Only a grant is limited to a scope; a revocation ends them all.
                consent_scope: (word == "granted").then_some("analyze:capacity"),
                for_key: None,
                body: None,
                scope: ClaimScope::SelfCollective,
                valid_until_ms: None,
                replaces: None,
                head: head.as_ref(),
                voice: voice.as_ref(),
                prev: prev.as_ref(),
                cites: &cites,
                asserted_at_ms: now_ms() - 60_000,
            },
        )
        .expect("consent draft");
        let st = agent.engine.sign_draft(&draft).await.expect("sign consent");
        crate::ceg::store_row(&f.node.engine, &st)
            .await
            .expect("consent admitted")
    }

    struct Score<'a> {
        leaf: &'a str,
        score: f64,
        /// ms relative to now
        asserted: i64,
        expires: i64,
        at: BindingScope<'a>,
    }

    fn public(leaf: &str, score: f64) -> Score<'_> {
        Score {
            leaf,
            score,
            asserted: -30_000,
            expires: DAY_MS as i64,
            at: BindingScope::Federation,
        }
    }

    async fn score(f: &Fixture, agent: &Party, grant: RowId, s: Score<'_>) {
        let at = |d: i64| now_ms().checked_add_signed(d).expect("in range");
        let draft = capacity_score(
            &f.scorer.pen,
            &CapacityScore {
                subject: &agent.pen.iss,
                dimension: &format!("capacity:{}:v1", s.leaf),
                score: Some(s.score),
                confidence: Some(0.95),
                consent_basis: Vec::new(),
                cites: vec![grant],
                asserted_at_ms: at(s.asserted),
                expires_at_ms: Some(at(s.expires)),
                measure: CapacityMeasure::default(),
                relay: None,
                at: s.at,
            },
        )
        .expect("capacity draft");
        let st = f.scorer.engine.sign_draft(&draft).await.expect("sign");
        crate::ceg::store_row(&f.node.engine, &st)
            .await
            .expect("capacity row admitted");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn build_roster_serves_real_capacity_scores() {
        let f = fixture().await;
        let alpha = agent(&f, 0xA1).await;
        let bravo = agent(&f, 0xB2).await;
        let (ga, gb) = (
            consent(&f, &alpha, "granted").await,
            consent(&f, &bravo, "granted").await,
        );
        score(&f, &alpha, ga, public("composite", 0.87)).await;
        score(&f, &alpha, ga, public("core_identity", 0.9)).await;
        score(&f, &alpha, ga, public("integrity", 0.8)).await;
        score(&f, &bravo, gb, public("composite", 0.42)).await;

        let roster = build_roster(&f.node.engine).await.expect("roster");
        assert_eq!(roster.projection, "public_sample");
        assert_eq!(roster.agents.len(), 2, "{roster:?}");
        let of = |iss: &str| roster.agents.iter().find(|a| a.key_id == iss).unwrap();

        let a = of(&alpha.pen.iss);
        assert_eq!(a.capacity_composite, Some(0.87));
        assert_eq!(a.factors.get("core_identity"), Some(&0.9));
        assert_eq!(a.factors.get("integrity"), Some(&0.8));
        assert!(a.valid_until.is_some());
        let b = of(&bravo.pen.iss);
        assert_eq!(b.capacity_composite, Some(0.42));
        assert!(b.factors.is_empty());

        // The field names ciris.ai reads.
        let json = serde_json::to_value(&roster).expect("serialize");
        for k in ["key_id", "capacity_composite", "valid_until"] {
            assert!(json["agents"][0].get(k).is_some(), "{k}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_newest_score_wins_and_an_expired_one_is_gone() {
        let f = fixture().await;
        let a = agent(&f, 0xA1).await;
        let stale = agent(&f, 0xB2).await;
        let ga = consent(&f, &a, "granted").await;
        let gs = consent(&f, &stale, "granted").await;
        // Newest first in, so insertion order cannot be what decides.
        score(&f, &a, ga, public("composite", 0.9)).await;
        score(
            &f,
            &a,
            ga,
            Score {
                asserted: -50_000,
                ..public("composite", 0.1)
            },
        )
        .await;
        score(
            &f,
            &stale,
            gs,
            Score {
                asserted: -50_000,
                expires: -10_000,
                ..public("composite", 0.5)
            },
        )
        .await;

        let roster = build_roster(&f.node.engine).await.expect("roster");
        assert_eq!(roster.agents.len(), 1, "{roster:?}");
        assert_eq!(roster.agents[0].key_id, a.pen.iss);
        assert_eq!(roster.agents[0].capacity_composite, Some(0.9));
    }

    /// The roster is public. A score placed closer than the commons is held by
    /// this node and must not be published by it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_score_not_placed_in_public_is_not_published() {
        let f = fixture().await;
        let a = agent(&f, 0xA1).await;
        let g = consent(&f, &a, "granted").await;
        score(
            &f,
            &a,
            g,
            Score {
                at: BindingScope::SelfScope,
                ..public("composite", 0.7)
            },
        )
        .await;
        let roster = build_roster(&f.node.engine).await.expect("roster");
        assert!(roster.agents.is_empty(), "{roster:?}");
    }

    /// Admission no longer decides consent, so the row is held either way.
    /// Once the agent revokes, the published score goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_revoked_consent_takes_the_agent_off_the_roster() {
        let f = fixture().await;
        let a = agent(&f, 0xA1).await;
        let g = consent(&f, &a, "granted").await;
        score(&f, &a, g, public("composite", 0.7)).await;
        let before = build_roster(&f.node.engine).await.expect("roster");
        assert_eq!(before.agents.len(), 1, "precondition: {before:?}");

        consent(&f, &a, "revoked").await;
        let after = build_roster(&f.node.engine).await.expect("roster");
        assert!(after.agents.is_empty(), "{after:?}");
    }
}
