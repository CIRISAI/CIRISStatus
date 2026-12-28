//! CEG `observation:reachability:v1` `scores` attestation shape + the Flow-B emit
//! (probe → signed observation).
//!
//! This is the novel piece the StatusAdapter contributes to the node: it turns
//! the cost-safe probe results into **first-class, signed, replicable federation
//! data**.
//!
//! # Why this is an observation and not a liveness claim
//!
//! We cannot sign "billing is alive" — we do not know it. We know that at T,
//! from this node, a request to billing's health endpoint answered (or did not).
//! First-person experience is what this key is entitled to bind, so the row's
//! subject is **the observation**, which is genuinely ours: `attester ==
//! attested` is correct here, and `witness_relation` is `self`.
//!
//! `health:liveness` is the third-person claim, and persist's family rule for it
//! is *witness_relation MUST be external — a service never attests its own
//! liveness (attester != attested)*. Emitting it about ourselves was admitted
//! only by a wrong-axis gate (`attestation_type` rather than the envelope
//! dimension), and v31 ships that ban fully built. Moving there properly needs
//! each service to be a registered federation key it signs for itself — see
//! `FSD/MULTI_VANTAGE.md` §2 D5 for the decision and what it costs.
//!
//! The node never speaks *as* the substrate either (`system:*` is reserved and
//! would be rejected at admission).
//!
//! The node itself (engine, signing key, self-registration, consent:replication
//! peering, and A<->B replication) is ciris-server's job — `serve_with_adapter`
//! already self-registers this node's signing key in the federation directory, so
//! the rows emitted here are authored under a key that's already admitted. This
//! module is just the envelope shape + the sign-and-put recipe, driven from the
//! adapter's `run_lifecycle` loop.

/// The CEG dimension we emit on. Written by persist's own producer
/// (`ask::produce::reachability_observation`); kept here for logs and tests.
pub const DIMENSION: &str = "observation:reachability:v1";

/// Map a component health string → the CEG `scores` value:
/// operational `+1.0` / degraded `0.0` / outage `-1.0`.
pub fn liveness_score(status: &str) -> f64 {
    match status {
        crate::model::OPERATIONAL => 1.0,
        crate::model::DEGRADED => 0.0,
        crate::model::OUTAGE => -1.0,
        // Unknown is treated as "no positive signal" without asserting an outage.
        _ => 0.0,
    }
}

/// One `observation:reachability` claim, **one per observed target**.
///
/// One row per target rather than one folded row for the whole fabric: the old
/// shape named its targets only in prose, so no consumer could ask the corpus
/// what we had seen of *billing*. Per-subject rows are also what a second
/// vantage needs (`FSD/MULTI_VANTAGE.md` §4).
///
/// The members are the ones the family registers (CC 3.1.9.4). Since persist
/// v62 a row is a closed statement, not free JSON: the prose `context`, the
/// inline evidence objects, `stake` and `epistemic_mode` have no member there
/// and are no longer signed. What told direct from derivative is still on the
/// row: a derivative observation carries `via`. The detail itself is served by
/// `/api/v1/status`.
#[derive(Clone, Debug)]
pub struct ObservationEnvelope {
    /// **What we observed**, as a stable id in the same vocabulary the history
    /// tables use: `service:us.billing`, `provider:groq`, `auth:google_oauth`.
    /// Not a federation key: these have none, which is precisely why the claim
    /// is first-person (see the module doc), and the producer refuses one.
    pub observed: String,
    /// The endpoint we actually hit, when we hit one directly.
    pub endpoint: Option<String>,
    /// For a derivative observation: WHO told us, in the same id vocabulary.
    /// Absent means we made the request ourselves.
    pub via: Option<String>,
    /// `+1.0 | 0.0 | -1.0` (operational/degraded/outage).
    pub score: f64,
    /// How long it took, when we timed it ourselves.
    pub latency_ms: Option<i64>,
    /// Probe certainty `[0,1]`.
    pub confidence: f64,
    /// End of the freshness window. Tracks `status.observation_secs`, NOT the
    /// probe cadence: an expiry that outruns the emit cadence would let a
    /// consumer read a row as current after we stopped refreshing it.
    pub valid_until: chrono::DateTime<chrono::Utc>,
    /// When the observation was made.
    pub asserted_at: chrono::DateTime<chrono::Utc>,
}

impl ObservationEnvelope {
    /// The word the producer takes for our score (the inverse of
    /// [`liveness_score`]).
    fn score_word(&self) -> &'static str {
        if self.score > 0.0 {
            crate::model::OPERATIONAL
        } else if self.score < 0.0 {
            crate::model::OUTAGE
        } else {
            crate::model::DEGRADED
        }
    }
}

/// Map a `ProviderDetail.source` to the id of whoever told us.
///
/// `cirisproxy.us` → `service:us.proxy`. A `direct.*` source is not a teller at
/// all — we hit it ourselves — so it returns `None` and the caller emits a
/// `direct` observation.
fn via_id(source: &str) -> Option<String> {
    if source.starts_with("direct.") {
        return None;
    }
    let (who, region) = match source.split_once('.') {
        Some((w, r)) => (w, Some(r)),
        None => (source, None),
    };
    let svc = match who {
        "cirisproxy" => "proxy",
        "cirisbilling" => "billing",
        // Anything else keeps its own name rather than being forced into the
        // region.service shape — a wrong attribution is worse than a coarse one.
        other => return Some(format!("service:{other}")),
    };
    Some(match region {
        Some(r) => format!("service:{r}.{svc}"),
        None => format!("service:{svc}"),
    })
}

/// What we last signed about one target, so the next cycle can tell a repeat
/// from news.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmitRecord {
    pub score: f64,
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Should this target be signed this cycle?
///
/// # Why not just emit everything, every cycle
///
/// Because storage is not free, expiry is not deletion, and since persist v62
/// nothing deletes a row we signed (see `Config::observation_seconds`). Re-signing an
/// unchanged verdict every cycle produced 30,781 rows in a week on the US node,
/// 95% of which were expired the moment they were written and then kept
/// forever — inside a 388MB corpus on a 3.9GB box. A signed claim that repeats
/// what the last one said is not new evidence; it is the same evidence with a
/// fresh timestamp.
///
/// So: emit when the verdict CHANGED (news, and it must reach the fabric at
/// probe speed), or when the last emit is old enough that the row is nearing
/// expiry (the heartbeat, which is what keeps an unchanged target from silently
/// vanishing out of a consumer's `valid_at` window).
pub fn emit_due(
    prev: Option<EmitRecord>,
    score: f64,
    now: chrono::DateTime<chrono::Utc>,
    heartbeat: chrono::Duration,
) -> bool {
    match prev {
        // Never emitted: the fabric knows nothing about this target yet.
        None => true,
        // A changed verdict is the whole point of the plane. Note `!=` on f64 is
        // exact on purpose — these are the three constants +1.0/0.0/-1.0 that
        // `liveness_score` returns, not measurements.
        Some(p) if p.score != score => true,
        Some(p) => now - p.at >= heartbeat,
    }
}

/// Turn one aggregated snapshot into the per-target observation envelopes to
/// sign — **the whole emit set for a cycle**, so its size is the thing to look
/// at when reasoning about the write quota (`Config::observation_seconds`).
///
/// Direct targets (we made the request) carry `endpoint`. Everything a service told us about its own
/// upstreams is derivative and carries `via`: we did not touch Groq, we
/// touched the proxy and it told us about Groq. Collapsing those two into one
/// claim is how a proxy outage reads as eight provider outages.
pub fn observation_envelopes(
    cfg: &crate::config::Config,
    agg: &crate::model::AggregatedStatus,
    now: chrono::DateTime<chrono::Utc>,
    valid_until: chrono::DateTime<chrono::Utc>,
) -> Vec<ObservationEnvelope> {
    let mut out = Vec::new();
    let mut push = |observed: String,
                    endpoint: Option<String>,
                    via: Option<String>,
                    status: &str,
                    latency_ms: Option<i64>| {
        // A derivative claim is worth less than one we made ourselves, and
        // saying so is the honest use of the field.
        let confidence = if via.is_none() { 0.9 } else { 0.7 };
        out.push(ObservationEnvelope {
            observed,
            endpoint,
            via,
            score: liveness_score(status),
            latency_ms,
            confidence,
            valid_until,
            asserted_at: now,
        });
    };

    // ── Direct: the region services we probe ourselves. ──
    for (region_key, region) in &agg.regions {
        let spec = cfg.regions.iter().find(|r| r.key == region_key);
        for (svc, summ) in &region.services {
            let endpoint = spec.and_then(|r| match svc.as_str() {
                "billing" => r.billing_url.clone(),
                "proxy" => r.proxy_url.clone(),
                _ => None,
            });
            push(
                format!("service:{region_key}.{svc}"),
                endpoint,
                None,
                &summ.status,
                summ.latency_ms,
            );
        }
    }

    // ── Direct: infrastructure (region hosts + the container registry). ──
    for (key, infra) in &agg.infrastructure {
        let endpoint = if key == "github" {
            Some(cfg.ghcr_url.clone())
        } else {
            cfg.regions
                .iter()
                .find(|r| r.infra_provider == key)
                .and_then(|r| r.infra_url.clone())
        };
        push(
            format!("infra:{key}"),
            endpoint,
            None,
            &infra.status,
            infra.latency_ms,
        );
    }

    // ── Providers, direct or reported, each keeping its own provenance. ──
    let provider_sets: [(
        &str,
        &std::collections::BTreeMap<String, crate::model::ProviderDetail>,
    ); 4] = [
        ("auth", &agg.auth_providers),
        ("provider", &agg.llm_providers),
        ("provider", &agg.internal_providers),
        ("database", &agg.database_providers),
    ];
    for (prefix, set) in provider_sets {
        for (name, d) in set {
            let source = d.source.clone().unwrap_or_default();
            let via = via_id(&source);
            let endpoint = if via.is_none() {
                cfg.auth_targets
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, u)| u.clone())
                    .or_else(|| {
                        cfg.external
                            .iter()
                            .find(|e| e.key == name)
                            .map(|e| e.url.clone())
                    })
            } else {
                None
            };
            push(
                format!("{prefix}:{name}"),
                endpoint,
                via,
                &d.status,
                d.latency_ms,
            );
        }
    }

    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Flow B emit — REAL signing + emission via the node's shared persist Engine.
// The node's signing key is already self-registered by ciris-server's
// `serve_with_adapter`, so a row authored here passes the attesting-key gate.
// ─────────────────────────────────────────────────────────────────────────────

use anyhow::Result;
use ciris_server::ciris_persist::ask::produce::{
    reachability_observation, BindingScope, Pen, ReachabilityObservation,
};
use ciris_server::ciris_persist::federation::edition2::ingest::StatementOutcome;
use ciris_server::ciris_persist::federation::edition2::names::RowId;
use ciris_server::ciris_persist::federation::edition2::produce::signer_identity;
use ciris_server::ciris_persist::prelude::Engine;

/// The key this node signs with, as persist's producers take it.
async fn node_pen(engine: &Engine) -> Result<Pen> {
    let signer = engine
        .composite_signer("ciris_status.observation")
        .map_err(|e| anyhow::anyhow!("this node's signing key: {e}"))?;
    let (kid, iss) = signer_identity(signer)
        .await
        .map_err(|e| anyhow::anyhow!("this node's identity: {e}"))?;
    Ok(Pen { kid, iss })
}

/// Sign + store ONE `observation:reachability` row (one observed target) in
/// this node's own corpus, returning its row id (hex).
///
/// Persist v62 replaced the JSON-envelope producer. `emit_attestation_self`
/// still EXISTS and still compiles, but answers `Unsupported` at run time, so
/// the tests below read the row back rather than trust the call. The path now
/// is persist's own drafter for this family (CIRISPersist#1340), signed by the
/// engine, put through the statement door.
///
/// The row is ours by construction: the drafter takes no subject, so
/// signer == subject. It is placed at `federation` because it is published for
/// peers to read; a `self` placement would never leave this node.
pub async fn emit_observation(engine: &Engine, env: &ObservationEnvelope) -> Result<String> {
    let pen = node_pen(engine).await?;
    let ms = |t: chrono::DateTime<chrono::Utc>| u64::try_from(t.timestamp_millis()).unwrap_or(0);
    let draft = reachability_observation(
        &pen,
        &ReachabilityObservation {
            observed: &env.observed,
            endpoint: env.endpoint.as_deref(),
            via: env.via.as_deref(),
            score: env.score_word(),
            latency_ms: env.latency_ms.and_then(|v| u64::try_from(v).ok()),
            confidence: Some(env.confidence),
            evidence_refs: &[],
            asserted_at_ms: ms(env.asserted_at),
            valid_until_ms: Some(ms(env.valid_until)),
            at: BindingScope::Federation,
        },
    )
    .map_err(|e| anyhow::anyhow!("draft {DIMENSION}: {e}"))?;
    let statement = engine
        .sign_draft(&draft)
        .await
        .map_err(|e| anyhow::anyhow!("sign {DIMENSION}: {e}"))?;
    Ok(store_row(engine, &statement).await?.hex())
}

/// Put one signed row through the statement door and insist that it STANDS.
///
/// The door also answers `Ok` for a row it keeps but does not yet count (its
/// signer's key record is missing, a second voice is awaited). For a row we
/// meant to publish that is a failure, not a quieter success.
pub(crate) async fn store_row(engine: &Engine, statement: &[u8]) -> Result<RowId> {
    match engine
        .put_edition2_statement(statement, None)
        .await
        .map_err(|e| anyhow::anyhow!("statement refused: {e}"))?
    {
        StatementOutcome::Row { row_id, .. } => Ok(row_id),
        other => Err(anyhow::anyhow!("statement held, not standing: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_map_to_pm1() {
        assert_eq!(liveness_score(crate::model::OPERATIONAL), 1.0);
        assert_eq!(liveness_score(crate::model::DEGRADED), 0.0);
        assert_eq!(liveness_score(crate::model::OUTAGE), -1.0);
        assert_eq!(liveness_score("unknown"), 0.0);
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    // ── The snapshot → envelope-set builder ──────────────────────────────────
    fn snapshot() -> crate::model::AggregatedStatus {
        use crate::model::*;
        use std::collections::BTreeMap;
        let mut services = BTreeMap::new();
        services.insert(
            "billing".to_string(),
            ServiceSummary {
                name: "Billing & Authentication".into(),
                status: OPERATIONAL.into(),
                latency_ms: Some(84),
                upstream_status: Some(DEGRADED.into()),
            },
        );
        services.insert(
            "proxy".to_string(),
            ServiceSummary {
                name: "LLM Proxy".into(),
                status: OPERATIONAL.into(),
                latency_ms: Some(90),
                upstream_status: None,
            },
        );
        let mut regions = BTreeMap::new();
        regions.insert(
            "us".to_string(),
            RegionStatus {
                name: "US (Chicago)".into(),
                status: OPERATIONAL.into(),
                services,
            },
        );
        let mut infrastructure = BTreeMap::new();
        infrastructure.insert(
            "github".to_string(),
            InfrastructureStatus {
                name: "Container Registry".into(),
                status: OPERATIONAL.into(),
                provider: "github".into(),
                latency_ms: Some(210),
            },
        );
        let mut llm = BTreeMap::new();
        llm.insert(
            "groq".to_string(),
            ProviderDetail {
                status: OUTAGE.into(),
                latency_ms: None,
                source: Some("cirisproxy.us".into()),
            },
        );
        let mut auth = BTreeMap::new();
        auth.insert(
            "google_oauth".to_string(),
            ProviderDetail {
                status: OPERATIONAL.into(),
                latency_ms: Some(120),
                source: Some("direct.google_oauth".into()),
            },
        );
        AggregatedStatus {
            status: OPERATIONAL.into(),
            indicator: indicator_for(OPERATIONAL),
            capabilities: BTreeMap::new(),
            vantage_failure: false,
            timestamp: "2026-06-16T00:00:00Z".into(),
            age_seconds: 0,
            stale: false,
            last_incident: None,
            regions,
            infrastructure,
            llm_providers: llm,
            auth_providers: auth,
            database_providers: BTreeMap::new(),
            internal_providers: BTreeMap::new(),
        }
    }

    fn built() -> Vec<ObservationEnvelope> {
        let mut cfg = crate::config::Config::defaults(String::new());
        cfg.auth_targets = vec![(
            "google_oauth".to_string(),
            "https://oauth2.googleapis.com/tokeninfo".to_string(),
        )];
        if let Some(us) = cfg.regions.iter_mut().find(|r| r.key == "us") {
            us.billing_url = Some("https://billing.example/health".into());
            us.proxy_url = Some("https://proxy.example/v1/status".into());
        }
        observation_envelopes(
            &cfg,
            &snapshot(),
            at("2026-06-16T00:00:00Z"),
            at("2026-06-16T00:05:00Z"),
        )
    }

    fn find<'a>(v: &'a [ObservationEnvelope], observed: &str) -> &'a ObservationEnvelope {
        v.iter()
            .find(|e| e.observed == observed)
            .unwrap_or_else(|| panic!("no envelope for {observed}"))
    }

    #[test]
    fn every_observed_target_gets_its_own_row() {
        let envs = built();
        for want in [
            "service:us.billing",
            "service:us.proxy",
            "infra:github",
            "provider:groq",
            "auth:google_oauth",
        ] {
            let _ = find(&envs, want);
        }
        assert_eq!(envs.len(), 5, "one row per target, no folding");
    }

    #[test]
    fn what_we_probed_is_direct_and_carries_its_endpoint() {
        let envs = built();
        let billing = find(&envs, "service:us.billing");
        assert_eq!(
            billing.endpoint.as_deref(),
            Some("https://billing.example/health")
        );
        assert_eq!(billing.via, None);
        assert_eq!(billing.latency_ms, Some(84));
    }

    #[test]
    fn what_a_service_told_us_is_derivative_and_names_the_teller() {
        // We never touched Groq. We touched the proxy, and it told us. Merging
        // those into one first-person claim is how one proxy outage reads as
        // eight independent provider outages.
        let envs = built();
        let groq = find(&envs, "provider:groq");
        assert_eq!(groq.via.as_deref(), Some("service:us.proxy"));
        assert_eq!(groq.endpoint, None);
        assert!(
            groq.confidence < find(&envs, "service:us.billing").confidence,
            "hearsay must not be worth as much as a measurement we made"
        );
    }

    #[test]
    fn a_directly_probed_provider_is_not_hearsay() {
        // 0.3.45 started probing the identity providers ourselves precisely so
        // their health stopped being a value lifted out of billing's report.
        let envs = built();
        let google = find(&envs, "auth:google_oauth");
        assert_eq!(google.via, None);
        assert_eq!(
            google.endpoint.as_deref(),
            Some("https://oauth2.googleapis.com/tokeninfo")
        );
    }

    #[test]
    fn via_maps_a_source_to_the_teller_and_refuses_to_guess() {
        assert_eq!(via_id("cirisproxy.eu").as_deref(), Some("service:eu.proxy"));
        assert_eq!(
            via_id("cirisbilling.us").as_deref(),
            Some("service:us.billing")
        );
        // Not ours to reshape: keep the name we were given rather than forcing
        // it into region.service and attributing the claim to the wrong node.
        assert_eq!(via_id("cirislens").as_deref(), Some("service:cirislens"));
        // We hit it ourselves — there is no teller.
        assert_eq!(via_id("direct.google_oauth"), None);
    }

    #[test]
    fn a_cycle_fits_inside_the_write_quota() {
        // persist charges PeerWriteQuota per put, keyed on the AUTHOR:
        // 14_400 rows/day. At the 300s default that is 288 cycles/day, so a
        // cycle has ~50 rows of room. This test exists so that adding targets
        // is a decision rather than an accident.
        const SUSTAINED_ROWS_PER_DAY: usize = 14_400;
        const DEFAULT_OBSERVATION_SECS: usize = 300;
        let cycles_per_day = 86_400 / DEFAULT_OBSERVATION_SECS;
        let per_cycle = built().len();
        assert!(
            per_cycle * cycles_per_day < SUSTAINED_ROWS_PER_DAY / 2,
            "{per_cycle} rows/cycle × {cycles_per_day} cycles leaves no headroom for a peer"
        );
    }

    // ── emit_due: what earns a signature ─────────────────────────────────────
    fn t(mins: i64) -> chrono::DateTime<chrono::Utc> {
        at("2026-06-16T00:00:00Z") + chrono::Duration::minutes(mins)
    }

    #[test]
    fn a_target_never_seen_is_always_emitted() {
        assert!(emit_due(None, 1.0, t(0), chrono::Duration::minutes(15)));
    }

    #[test]
    fn a_changed_verdict_is_news_and_does_not_wait_for_the_heartbeat() {
        // One minute after a healthy row, the target goes down. The whole point
        // of the plane is that this reaches the fabric now, not in fourteen
        // minutes.
        let prev = EmitRecord {
            score: 1.0,
            at: t(0),
        };
        assert!(emit_due(
            Some(prev),
            -1.0,
            t(1),
            chrono::Duration::minutes(15)
        ));
    }

    #[test]
    fn an_unchanged_verdict_waits_for_the_heartbeat() {
        let prev = EmitRecord {
            score: 1.0,
            at: t(0),
        };
        let beat = chrono::Duration::minutes(15);
        // This is the case that produced 30,781 rows in a week: nothing has
        // happened, and we used to sign that fact every cycle anyway.
        assert!(!emit_due(Some(prev), 1.0, t(1), beat));
        assert!(!emit_due(Some(prev), 1.0, t(14), beat));
        assert!(
            emit_due(Some(prev), 1.0, t(15), beat),
            "heartbeat is inclusive"
        );
        assert!(emit_due(Some(prev), 1.0, t(30), beat));
    }

    #[test]
    fn a_degraded_target_that_recovers_is_emitted_immediately() {
        let prev = EmitRecord {
            score: 0.0,
            at: t(0),
        };
        assert!(emit_due(
            Some(prev),
            1.0,
            t(2),
            chrono::Duration::minutes(15)
        ));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Flow B — the emit path on a real node, and the row READ BACK. "It returned
// Ok" is not enough here: the producer this replaced still compiles and does
// nothing.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod flow_b_emit {
    use super::*;
    use crate::testkit::Party;
    use ciris_server::ciris_persist::ask::rows::decode_statement;
    use ciris_server::ciris_verify_core::cde::Value;
    use ciris_server::ciris_verify_core::namespace_match::family_id;

    fn sample(observed: &str, status: &str) -> ObservationEnvelope {
        let now = chrono::Utc::now();
        ObservationEnvelope {
            observed: observed.into(),
            endpoint: Some("https://billing.example/health".into()),
            via: None,
            score: liveness_score(status),
            latency_ms: Some(84),
            confidence: 0.9,
            valid_until: now + chrono::Duration::seconds(300),
            asserted_at: now,
        }
    }

    async fn held(p: &Party) -> Vec<Value> {
        p.engine
            .federation_directory()
            .edition2_statements_about(&family_id("observation:reachability"), &p.pen.iss)
            .await
            .expect("read back")
            .iter()
            .map(|b| {
                let r = decode_statement(b).expect("decodes");
                assert_eq!(r.iss, r.sub, "an observation is about its own signer");
                r.payload
            })
            .collect()
    }

    fn text(v: &Value, k: &str) -> Option<String> {
        v.get_text(k).and_then(Value::as_text).map(str::to_owned)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_observation_is_signed_stored_and_reads_back() {
        let node = Party::node(0x42).await;
        let mut derived = sample("provider:groq", crate::model::OUTAGE);
        derived.endpoint = None;
        derived.via = Some("service:us.proxy".into());
        for env in [
            sample("service:us.billing", crate::model::OPERATIONAL),
            derived,
        ] {
            let id = emit_observation(&node.engine, &env).await.expect("emit");
            assert_eq!(id.len(), 64, "a row id: {id}");
        }

        let rows = held(&node).await;
        assert_eq!(rows.len(), 2);
        let of = |o: &str| {
            rows.iter()
                .find(|r| text(r, "observed").as_deref() == Some(o))
                .unwrap()
        };
        let billing = of("service:us.billing");
        assert_eq!(text(billing, "dimension").as_deref(), Some(DIMENSION));
        assert_eq!(text(billing, "cohort_scope").as_deref(), Some("federation"));
        assert_eq!(text(billing, "witness_relation").as_deref(), Some("self"));
        assert!(text(billing, "via").is_none(), "we made this request");
        assert_eq!(billing.get_text("score"), Some(&Value::Uint(1_000_000)));
        assert_eq!(billing.get_text("latency_ms"), Some(&Value::Uint(84)));
        assert!(billing.get_text("valid_until").is_some());

        let groq = of("provider:groq");
        assert_eq!(text(groq, "via").as_deref(), Some("service:us.proxy"));
        assert_eq!(groq.get_text("score"), Some(&Value::Nint(999_999)));
    }

    /// A node whose key record is not in its corpus has not attested anything,
    /// and must hear so rather than log an emit that no reader can see.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unregistered_node_is_told_it_attested_nothing() {
        let stranger = Party::new(0x43, "node").await;
        let r = emit_observation(
            &stranger.engine,
            &sample("service:us.billing", crate::model::OPERATIONAL),
        )
        .await;
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn every_status_maps_to_a_word_the_producer_takes() {
        for s in [
            crate::model::OPERATIONAL,
            crate::model::DEGRADED,
            crate::model::OUTAGE,
        ] {
            assert_eq!(sample("x", s).score_word(), s);
        }
        assert_eq!(sample("x", "unknown").score_word(), crate::model::DEGRADED);
    }
}
