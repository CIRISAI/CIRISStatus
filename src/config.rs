//! StatusAdapter configuration — the probe targets, poll cadence, and CORS
//! origins for the status page. **Zero env** (Server 0.5 zero-env model): every
//! one of these is a signed `config:*` CEG object, owner-authored via
//! `POST /v1/config`, read at runtime through `ciris_server::graph_config`.
//!
//! The node's identity, listen address, peering, and data dir are NOT here —
//! they belong to `ciris_server::ServerConfig` (resolved from `--home`/`--key-id`
//! plus the node's own `config:*`). This module resolves ONLY the adapter's concerns,
//! and only from the corpus (`graph_config::get_*(&engine, KEY)`),
//! with baked defaults so a fresh, unconfigured node runs cleanly (no probes,
//! empty roster until replication).
//!
//! Config key reference (all under the `status.` namespace):
//!
//! | key                                | type | default              |
//! |------------------------------------|------|----------------------|
//! | `status.poll_secs`                 | i64  | `60`                 |
//! | `status.cors_origins`              | list | baked ciris.ai set   |
//! | `status.grafana_url`               | str  | — (skipped)          |
//! | `status.database_url`              | str  | — (skipped)          |
//! | `status.ghcr_url`                  | str  | `https://ghcr.io/v2/`|
//! | `status.region.<r>.name`           | str  | baked region label   |
//! | `status.region.<r>.billing_url`    | str  | — (skipped)          |
//! | `status.region.<r>.proxy_url`      | str  | — (skipped)          |
//! | `status.region.<r>.infra_url`      | str  | — (skipped)          |
//! | `status.external.<p>.url`          | str  | — (skipped)          |
//! | `status.external.<p>.api_key`      | str  | —                    |
//! | `status.external.<p>.auth`         | bool | `false` (keyless)    |
//! | `status.ci.owner`                  | str  | `CIRISAI`            |
//! | `status.ci.repos`                  | list | the substrate five   |
//! | `status.ci.token`                  | str  | — (unauthenticated)  |
//! | `status.ci.poll_secs`              | i64  | `300`                |
//!
//! `<r>` ∈ {`us`,`eu`}; `<p>` ∈ {`exa`,`brave`,`serper`,`tavily`}. A region/
//! external provider is probed only when its `*_url` config key is set; an unset
//! key simply omits that component (exactly as the old `*_URL` env behaved).

use std::path::Path;
use std::sync::Arc;

use ciris_server::ciris_persist::prelude::Engine;
use ciris_server::graph_config;

/// One regional deployment (US / EU): its public billing + proxy `/v1/status`
/// surfaces, plus the host's infrastructure health URL.
#[derive(Clone)]
pub struct Region {
    pub key: &'static str, // "us" / "eu"
    pub name: String,      // "US (Chicago)"
    /// Physics floor for probes to this region, subtracted before the latency
    /// threshold. A US→EU probe carries ~450-520ms of transatlantic RTT before
    /// anything is wrong; judging it against a US-local constant makes EU
    /// structurally closer to `degraded` for identical health (FSD §3.4).
    /// CONFIGURED, never learned — a learned baseline drifts upward during a
    /// slow degradation and quietly redefines normal.
    pub latency_baseline_ms: i64,
    pub billing_url: Option<String>,
    pub proxy_url: Option<String>,
    pub infra_url: Option<String>,
    pub infra_provider: &'static str, // "vultr" / "hetzner"
}

/// A directly-probed external provider (search APIs).
///
/// COST SAFETY: a health check that sends the live API key is a *billable* call
/// for some providers — Brave bills health checks (the old CIRISLens code had to
/// disable Brave for exactly this). So by default we probe **keyless**
/// (reachability only — billable APIs reject an unauthenticated request before
/// doing any billable work). The key is sent ONLY when `authenticated` is set
/// (`status.external.<p>.auth = true`), which an owner should enable *only* for a
/// provider whose health endpoint is free.
#[derive(Clone)]
pub struct ExternalProvider {
    pub key: &'static str,     // "exa" / "brave" / "serper" / "tavily"
    pub display: &'static str, // "web_search" / "brave_search" / ...
    pub url: String,
    pub api_key: Option<String>,
    pub header: &'static str, // "x-api-key" / "X-Subscription-Token" / ...
    pub expected_text: Option<&'static str>, // e.g. exa expects "healthy"
    pub authenticated: bool,  // send the key (billable!) — opt-in per provider
}

/// Default `status.observation_secs`: how long an UNCHANGED target goes without
/// being signed again. A changed verdict is signed on the next probe cycle
/// whatever this says.
///
/// Six hours, raised from 900 s with persist v62. Until then a retention pass
/// deleted our expired rows, so a short heartbeat cost nothing lasting. Persist
/// v62 removed that door (`purge_attestation_v31`) and gives no other: a row
/// can be withdrawn, which adds a second row and frees nothing. Every heartbeat
/// is now kept for good, here and at every peer that replicates it, so the
/// default is sized as permanent growth. At 900 s, 25 unchanged targets would
/// write about 876,000 rows a year; at six hours, 36,500.
///
/// What it costs: a row's `valid_until` is twice this, so if this node dies, a
/// reader of the signed rows alone sees its last verdicts for up to 12 hours.
/// The page and `/api/v1/status` are unaffected; they age on the probe cadence.
pub const DEFAULT_OBSERVATION_SECS: u64 = 21_600;

#[derive(Clone)]
pub struct Config {
    /// SQLite path for the uptime-history table the poller writes (the status
    /// page's own append-only history store; distinct from the node corpus).
    /// DERIVED from the node `data_dir` — convention, not config, not env.
    pub db_path: String,
    pub poll_seconds: u64,
    /// **Heartbeat** for the signed `observation:reachability:v1` plane — the
    /// longest a target goes without a fresh row when nothing about it changes.
    /// A CHANGED verdict is signed at probe speed regardless (`ceg::emit_due`);
    /// this only bounds the quiet case.
    ///
    /// Authoring is metered: persist charges `PeerWriteQuota` inside
    /// `put_attestation` on every backend, keyed on the row's author with no
    /// exemption for a node's own writes — 14,400 rows/day sustained. One row
    /// per observed target at a 60s probe cadence would spend the entire budget
    /// on ourselves and leave a peer nothing (the same bucket is charged again
    /// at any node that replicates us, since it is keyed on OUR key there too).
    ///
    /// The page and the SSE stream keep the 60s snapshot: human-facing freshness
    /// is a local concern. See `FSD/MULTI_VANTAGE.md` §2 D5.
    /// See [`DEFAULT_OBSERVATION_SECS`] for why the default is as long as it is.
    pub observation_seconds: u64,
    /// How often Flow A rebuilds the public roster from the corpus.
    ///
    /// Decoupled from `poll_seconds`: a pass reads every held capacity row and
    /// the consent of every agent it names.
    pub roster_seconds: u64,
    /// How often to call `malloc_trim(0)`, or `0` to leave the allocator alone.
    ///
    /// **Off by default, on purpose.** Trim reaches the fragmented free lists
    /// the arena cap does not, but the pages it returns fault back in on reuse
    /// — a real cost for a churn workload. Which way that trade lands on this
    /// node has not been measured, and the cap was not adopted on a guess
    /// either (CIRISStatus#69).
    pub malloc_trim_seconds: u64,
    pub version: &'static str,
    pub grafana_url: Option<String>,
    pub database_url: Option<String>, // local "postgresql" provider (TCP liveness)
    pub ghcr_url: String,
    pub regions: Vec<Region>,
    pub external: Vec<ExternalProvider>,
    pub cors_origins: Vec<String>,
    /// GitHub org owning the substrate repos `/api/v1/ci` reports on.
    pub ci_owner: String,
    /// Repos rendered as centipedes, in dependency order. Empty ⇒ CI polling off.
    pub ci_repos: Vec<String>,
    /// Optional GitHub token. Unset is workable — every poll is conditional and
    /// a `304` costs no rate limit — but a token raises the ceiling from 60 to
    /// 5000 requests/hour, which matters the first time each ETag goes stale.
    pub ci_token: Option<String>,
    /// CI poll cadence. Slower than the health cadence by default: five repos
    /// per cycle against a 60/hour unauthenticated ceiling.
    pub ci_poll_seconds: u64,
    /// Declared capability pools (FSD §2). Declared rather than inferred, so a
    /// member nobody measures shows as `unknown` instead of being absent and
    /// therefore invisibly fine.
    pub capabilities: Vec<crate::capability::CapabilitySpec>,
    /// `(id, url)` identity providers probed directly. Empty ⇒ auth health comes
    /// only from CIRISBilling's report, as before.
    pub auth_targets: Vec<(String, String)>,
}

/// The baked CORS allow-list used when `status.cors_origins` is unset.
fn default_cors_origins() -> Vec<String> {
    vec![
        "https://ciris.ai".into(),
        "https://www.ciris.ai".into(),
        "https://agents.ciris.ai".into(),
        "http://localhost:3000".into(),
        "http://localhost:8080".into(),
    ]
}

/// The static region scaffold (key + infra_provider + baked label). The probe
/// URLs are filled in from `config:*`; an empty-URL region is simply not probed.
const REGION_SPECS: &[(&str, &str, &str)] = &[
    ("us", "US (Chicago)", "vultr"),
    ("eu", "EU (Germany)", "hetzner"),
];

/// Identity providers we probe DIRECTLY, keyless, so their health is our own
/// observation rather than a value lifted out of CIRISBilling's self-report.
///
/// Without this, `auth_providers` and the billing service status came from the
/// SAME measurement: billing probes Google, folds the result into its own
/// status, and we surfaced both. Two dots moving together looked like
/// corroboration and was one observation rendered twice — with no way to tell
/// "Google is down" from "billing cannot reach Google".
///
/// Both endpoints are unauthenticated and free; the URLs mirror what
/// CIRISBilling probes, so the two observations are comparable.
pub const AUTH_SPECS: &[(&str, &str)] = &[
    ("google_oauth", "https://oauth2.googleapis.com/tokeninfo"),
    (
        "google_play",
        "https://androidpublisher.googleapis.com/$discovery/rest?version=v3",
    ),
];

/// The external-provider scaffold: (key, display, header, expected_text). The
/// url/api_key/auth are filled in from `config:*`; no url ⇒ not probed.
const EXTERNAL_SPECS: &[(&str, &str, &str, Option<&str>)] = &[
    ("exa", "web_search", "x-api-key", Some("healthy")),
    ("brave", "brave_search", "X-Subscription-Token", None),
    ("serper", "serper_search", "X-API-KEY", None),
    ("tavily", "tavily_search", "x-api-key", None),
];

/// Derive the uptime-history DB path from the node data dir (`<data_dir>/status.db`).
/// Convention only — never env, never config.
pub fn db_path_for(data_dir: &Path) -> String {
    data_dir.join("status.db").to_string_lossy().into_owned()
}

/// Every `config:*` value this node has, fetched ONCE.
///
/// # Why this exists
///
/// `graph_config::get_i64(engine, key)` reads as a keyed lookup and is a full
/// scan: `get_config` calls `live_config_rows`, which lists every attestation
/// this node authored and JSON-parses each envelope to find the dozen whose
/// dimension starts with `config:`. Per key. With no cache.
///
/// `Config::resolve` reads ~50 keys — scalars, per-region URLs, per-provider
/// settings, per-capability members, per-auth targets — so a cycle was ~50 full
/// scans of everything this node has ever signed. Measured on the US canonical:
/// 334,399 `pread64`s in 25s, all on `ciris_engine.db`, and ~20s of every
/// 60s cycle pinned at 100% of a core on a node whose corpus holds no traces
/// and whose roster is empty. It also got worse with every observation emitted,
/// because those rows share the attester key the scan seeks on.
///
/// The user-visible end of it: with four workers sitting in synchronous SQLite
/// reads, an arriving request waits for one to come free. Typical response was
/// 1.2ms and the outliers were 1-2 SECONDS — which is what made
/// `https://ciris.ai/status/` feel like it was not loading.
///
/// `list_configs` runs the same scan once and returns the lot, so this is one
/// scan per resolve instead of fifty. The shape of the underlying API is
/// CIRISServer#557; this is the consumer-side fix that does not wait for it.
struct Snapshot {
    entries: std::collections::BTreeMap<String, graph_config::ConfigEntry>,
}

impl Snapshot {
    async fn load(engine: &Arc<Engine>) -> Self {
        // `None` prefix: one fetch for every key. Filtering by prefix here would
        // not save a scan — `live_config_rows` reads them all either way — it
        // would only hide keys from a later reader.
        let entries = graph_config::list_configs(engine, None)
            .await
            .unwrap_or_default();
        Snapshot { entries }
    }

    fn i64(&self, key: &str) -> Option<i64> {
        self.entries.get(key).and_then(|e| e.value.as_i64())
    }

    fn bool(&self, key: &str) -> Option<bool> {
        self.entries.get(key).and_then(|e| match e.value {
            graph_config::ConfigValue::Bool(b) => Some(b),
            _ => None,
        })
    }

    /// A string key, treating empty as unset — so an owner can clear a probe
    /// target with `""` as well as by omitting it.
    fn str(&self, key: &str) -> Option<String> {
        self.entries
            .get(key)
            .and_then(|e| match &e.value {
                graph_config::ConfigValue::Str(s) => Some(s.clone()),
                _ => None,
            })
            .filter(|v| !v.trim().is_empty())
    }

    /// The raw string, empty INCLUDED. `""` is a real value for a key whose
    /// contract gives it meaning — `status.auth.<id>.url` set to empty disables
    /// that probe, and folding it to `None` here would silently re-enable it
    /// with the baked endpoint.
    fn str_raw(&self, key: &str) -> Option<String> {
        self.entries.get(key).and_then(|e| match &e.value {
            graph_config::ConfigValue::Str(s) => Some(s.clone()),
            _ => None,
        })
    }

    fn str_list(&self, key: &str) -> Option<Vec<String>> {
        self.entries.get(key).and_then(|e| match &e.value {
            graph_config::ConfigValue::List(items) => Some(
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
            ),
            _ => None,
        })
    }
}

impl Config {
    /// Resolve the adapter config from this node's OWN corpus (`config:*` CEG),
    /// with baked defaults for every unset key. `db_path` is derived by the
    /// caller from `ctx.cfg.data_dir` (convention) and threaded in here.
    ///
    /// Re-callable each poll cycle so an owner-authored config change is picked
    /// up live without a restart.
    pub async fn resolve(engine: &Arc<Engine>, db_path: String) -> Self {
        // ONE corpus read for the whole resolve. See `Snapshot`.
        let cfg = Snapshot::load(engine).await;

        let poll_seconds = cfg.i64("status.poll_secs").filter(|v| *v > 0).unwrap_or(60) as u64;

        // Never faster than the probe cadence: emitting an observation more
        // often than we observe would re-sign the same measurement under a new
        // instant, which is what an equivocation check is built to catch.
        let observation_seconds = cfg
            .i64("status.observation_secs")
            .filter(|v| *v > 0)
            .map(|v| v as u64)
            .unwrap_or(DEFAULT_OBSERVATION_SECS)
            .max(poll_seconds);

        let malloc_trim_seconds = cfg
            .i64("status.malloc_trim_secs")
            .filter(|v| *v >= 0)
            .unwrap_or(0) as u64;

        let roster_seconds = cfg
            .i64("status.roster_secs")
            .filter(|v| *v > 0)
            .unwrap_or(300)
            .max(poll_seconds as i64) as u64;

        let cors_origins = cfg
            .str_list("status.cors_origins")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_cors_origins);

        let mut regions = Vec::new();
        for (key, label, provider) in REGION_SPECS {
            let name = cfg
                .str(&format!("status.region.{key}.name"))
                .unwrap_or_else(|| (*label).to_string());
            regions.push(Region {
                key,
                name,
                latency_baseline_ms: cfg
                    .i64(&format!("status.region.{key}.latency_baseline_ms"))
                    .filter(|v| *v >= 0)
                    .unwrap_or(0),
                billing_url: cfg.str(&format!("status.region.{key}.billing_url")),
                proxy_url: cfg.str(&format!("status.region.{key}.proxy_url")),
                infra_url: cfg.str(&format!("status.region.{key}.infra_url")),
                infra_provider: provider,
            });
        }

        let mut external = Vec::new();
        for (key, display, header, expected) in EXTERNAL_SPECS {
            // A provider is probed only when its url is configured.
            if let Some(url) = cfg.str(&format!("status.external.{key}.url")) {
                let authenticated = cfg
                    .bool(&format!("status.external.{key}.auth"))
                    .unwrap_or(false);
                external.push(ExternalProvider {
                    key,
                    display,
                    url,
                    api_key: cfg.str(&format!("status.external.{key}.api_key")),
                    header,
                    expected_text: *expected,
                    authenticated,
                });
            }
        }

        let ghcr_url = cfg
            .str("status.ghcr_url")
            .unwrap_or_else(|| "https://ghcr.io/v2/".into());

        let ci_repos = cfg
            .str_list("status.ci.repos")
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| {
                crate::ci::DEFAULT_REPOS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            });

        Config {
            db_path,
            poll_seconds,
            observation_seconds,
            roster_seconds,
            malloc_trim_seconds,
            version: env!("CARGO_PKG_VERSION"),
            grafana_url: cfg.str("status.grafana_url"),
            database_url: cfg.str("status.database_url"),
            ghcr_url,
            regions,
            external,
            cors_origins,
            ci_owner: cfg
                .str("status.ci.owner")
                .unwrap_or_else(|| crate::ci::DEFAULT_OWNER.into()),
            ci_repos,
            ci_token: cfg.str("status.ci.token"),
            capabilities: resolve_capabilities(&cfg),
            auth_targets: resolve_auth_targets(&cfg),
            ci_poll_seconds: cfg
                .i64("status.ci.poll_secs")
                .filter(|v| *v > 0)
                .unwrap_or(300) as u64,
        }
    }

    /// Baked defaults only — no corpus read. The shape a fresh, unconfigured node
    /// runs with (no probes, baked CORS, 60s cadence). Used at router-build time
    /// (before the engine is reachable) and as a test seam.
    pub fn defaults(db_path: String) -> Self {
        let regions = REGION_SPECS
            .iter()
            .map(|(key, label, provider)| Region {
                key,
                name: (*label).to_string(),
                latency_baseline_ms: 0,
                billing_url: None,
                proxy_url: None,
                infra_url: None,
                infra_provider: provider,
            })
            .collect();
        Config {
            db_path,
            poll_seconds: 60,
            observation_seconds: DEFAULT_OBSERVATION_SECS,
            roster_seconds: 300,
            malloc_trim_seconds: 0,
            version: env!("CARGO_PKG_VERSION"),
            grafana_url: None,
            database_url: None,
            ghcr_url: "https://ghcr.io/v2/".into(),
            regions,
            external: Vec::new(),
            cors_origins: default_cors_origins(),
            ci_owner: crate::ci::DEFAULT_OWNER.into(),
            ci_repos: crate::ci::DEFAULT_REPOS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ci_token: None,
            ci_poll_seconds: 300,
            capabilities: crate::capability::default_specs(),
            auth_targets: AUTH_SPECS
                .iter()
                .map(|(k, u)| (k.to_string(), u.to_string()))
                .collect(),
        }
    }
}

/// Resolve declared capability pools. `status.capability.<id>.members` is a
/// list in call-path order, `*` marking the primary (`deepinfra*,openrouter`);
/// `status.capability.<id>.min_available` is the threshold. Unset → the baked
/// default, so a fresh node still declares what it expects to measure.
fn resolve_capabilities(cfg: &Snapshot) -> Vec<crate::capability::CapabilitySpec> {
    let mut out = Vec::new();
    for spec in crate::capability::default_specs() {
        let members = cfg
            .str_list(&format!("status.capability.{}.members", spec.id))
            .filter(|v: &Vec<String>| !v.is_empty())
            .map(|v| {
                v.iter()
                    .map(|m| {
                        let primary = m.ends_with('*');
                        (m.trim_end_matches('*').trim().to_string(), primary)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or(spec.members);
        let min_available = cfg
            .i64(&format!("status.capability.{}.min_available", spec.id))
            .filter(|v| *v > 0)
            .map(|v| v as usize)
            .unwrap_or(spec.min_available);
        out.push(crate::capability::CapabilitySpec {
            id: spec.id,
            label: spec.label,
            members,
            min_available,
        });
    }
    out
}

/// Direct identity-provider probes. `status.auth.<id>.url` overrides the baked
/// endpoint; setting it to `""` disables that probe and falls back to billing's
/// report alone.
fn resolve_auth_targets(cfg: &Snapshot) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (id, default_url) in AUTH_SPECS {
        // RAW, not `str()`: an empty value here is meaningful. The docs above
        // promise that setting the key to `""` disables the probe, and the
        // `is_empty` test below is what delivers that — filtering empty to
        // `None` first would fall through to the baked endpoint and turn the
        // probe back on.
        let url = cfg
            .str_raw(&format!("status.auth.{id}.url"))
            .unwrap_or_else(|| (*default_url).to_string());
        if !url.trim().is_empty() {
            out.push(((*id).to_string(), url));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn defaults_are_zero_probe_and_baked_cors() {
        let cfg = Config::defaults("/tmp/x/status.db".into());
        assert_eq!(cfg.poll_seconds, 60);
        assert_eq!(cfg.ghcr_url, "https://ghcr.io/v2/");
        assert!(cfg.grafana_url.is_none());
        assert!(cfg.database_url.is_none());
        assert!(cfg.external.is_empty(), "no probes on a fresh node");
        // The region scaffold exists (keys/labels) but is not probed (no URLs).
        assert_eq!(cfg.regions.len(), 2);
        assert!(cfg
            .regions
            .iter()
            .all(|r| r.billing_url.is_none() && r.proxy_url.is_none() && r.infra_url.is_none()));
        assert!(cfg.cors_origins.contains(&"https://ciris.ai".to_string()));
    }

    #[test]
    fn db_path_is_derived_from_data_dir() {
        let p = db_path_for(&PathBuf::from("/var/lib/ciris/data"));
        assert_eq!(p, "/var/lib/ciris/data/status.db");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// config:* resolve proof — seeds signed config:v1 CEG objects via set_config and
// asserts `Config::resolve` reads them back (zero env; the corpus IS the config).
// Mirrors the node runtime: the node key must be self-registered (what
// serve_with_adapter does at boot) before set_config's put_attestation admits.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod config_ceg {
    use super::*;
    use crate::testkit::Party;
    use ciris_server::graph_config::{set_config, ConfigScope, ConfigValue};

    /// `status.auth.<id>.url = ""` DISABLES that probe. The batched resolve
    /// nearly lost this: the old code read the raw value and tested `is_empty`
    /// below, so folding empty to `None` first would have fallen through to the
    /// baked endpoint and turned the probe back ON — the exact inverse of what
    /// the operator asked for, and silent.
    #[tokio::test]
    async fn an_empty_auth_url_disables_that_probe() {
        let p = Party::node(0x11).await;
        let (engine, node) = (p.engine.clone(), p.pen.iss.as_str());

        let baked = Config::defaults(String::new());
        assert!(
            baked.auth_targets.iter().any(|(k, _)| k == "google_play"),
            "precondition: google_play is probed by default"
        );

        set_config(
            &engine,
            "status.auth.google_play.url",
            ConfigValue::Str(String::new()),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set empty google_play url");

        let cfg = Config::resolve(&engine, String::new()).await;
        assert!(
            !cfg.auth_targets.iter().any(|(k, _)| k == "google_play"),
            "an empty url must disable the probe, not fall back to the baked one: {:?}",
            cfg.auth_targets
        );
        // The other target is untouched — disabling one is not disabling all.
        assert!(cfg.auth_targets.iter().any(|(k, _)| k == "google_oauth"));
    }

    #[tokio::test]
    async fn resolve_reads_seeded_config_objects() {
        let p = Party::node(0x11).await;
        let (engine, node) = (p.engine.clone(), p.pen.iss.as_str());

        // Seed an owner-authored config:* set.
        set_config(
            &engine,
            "status.poll_secs",
            ConfigValue::I64(15),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set poll_secs");
        set_config(
            &engine,
            "status.cors_origins",
            ConfigValue::List(vec![serde_json::Value::String(
                "https://example.test".into(),
            )]),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set cors_origins");
        set_config(
            &engine,
            "status.region.us.billing_url",
            ConfigValue::Str("https://billing.us.test/".into()),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set us billing_url");
        set_config(
            &engine,
            "status.external.exa.url",
            ConfigValue::Str("https://exa.test/health".into()),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set exa url");
        set_config(
            &engine,
            "status.external.exa.auth",
            ConfigValue::Bool(true),
            node,
            ConfigScope::Local,
        )
        .await
        .expect("set exa auth");

        let cfg = Config::resolve(&engine, "/data/status.db".into()).await;

        assert_eq!(cfg.poll_seconds, 15, "poll cadence from config:*");
        assert_eq!(cfg.cors_origins, vec!["https://example.test".to_string()]);
        let us = cfg.regions.iter().find(|r| r.key == "us").unwrap();
        assert_eq!(us.billing_url.as_deref(), Some("https://billing.us.test/"));
        // Only exa is configured with a url ⇒ exactly one external probe, authed.
        assert_eq!(cfg.external.len(), 1);
        assert_eq!(cfg.external[0].key, "exa");
        assert!(cfg.external[0].authenticated);
        // db_path is the caller-derived value, never from config:*.
        assert_eq!(cfg.db_path, "/data/status.db");
    }

    #[tokio::test]
    async fn resolve_falls_back_to_defaults_on_empty_corpus() {
        let engine = Party::node(0x11).await.engine;

        // No config:* authored → baked defaults (the fresh-node path).
        let cfg = Config::resolve(&engine, "/data/status.db".into()).await;
        assert_eq!(cfg.poll_seconds, 60);
        assert!(cfg.external.is_empty());
        assert!(cfg.regions.iter().all(|r| r.billing_url.is_none()));
        assert!(cfg.cors_origins.contains(&"https://ciris.ai".to_string()));
    }
}
