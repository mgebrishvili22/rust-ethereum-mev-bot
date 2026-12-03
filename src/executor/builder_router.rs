use tracing::info;

use crate::executor::relay_reputation::RelayReputationManager;

/// Known block share percentages for major builders (2026-Q1 estimates).
/// Flashbots relay with `builders` param routes to Titan (48%) + Flashbots (33%) + others,
/// so its effective share is high. Direct builder shares reflect their independent block production.
fn get_block_share(url: &str) -> f64 {
    if url.contains("beaverbuild.org") {
        return 0.14;
    }
    if url.contains("titan") {
        return 0.20;
    }
    if url.contains("flashbots") {
        return 0.33;
    }
    if url.contains("rsync") {
        return 0.08;
    }
    if url.contains("lightspeed") {
        return 0.05;
    }
    if url.contains("blxrbdn") {
        return 0.06;
    }
    if url.contains("ultrasound") {
        return 0.04;
    }
    if url.contains("builder0x69") {
        return 0.03;
    }
    if url.contains("aestus") {
        return 0.02;
    }
    0.02
}

/// Minimum composite score to include a builder in routing.
/// Below this threshold, the builder is skipped even if not blacklisted.
const MIN_BUILDER_SCORE: f64 = 0.15;

// Scoring weights
const W_SUCCESS_RATE: f64 = 0.35;
const W_LATENCY: f64 = 0.25;
const W_BLOCK_SHARE: f64 = 0.25;
const W_CONFIDENCE: f64 = 0.15;

/// Maximum latency (ms) used for normalization. Builders slower than this score 0.0 on latency.
const MAX_LATENCY_MS: f64 = 1000.0;

#[derive(Debug, Clone)]
pub struct BuilderRanking {
    pub name: String,
    pub score: f64,
    pub success_rate: f64,
    pub avg_latency_ms: u64,
    pub block_share: f64,
}

#[derive(Debug, Clone)]
pub struct RoutingPlan {
    /// All builders ranked by composite score (highest first).
    pub ranked: Vec<BuilderRanking>,
    /// Indices into the original `builder_urls` slice that should be skipped.
    pub skip_indices: Vec<usize>,
    /// Recommended bribe adjustment based on builder coverage health.
    pub bribe_adjustment: i8,
}

/// Stateless builder routing optimizer.
///
/// Uses `RelayReputationManager` stats combined with static block-share data
/// to rank, filter, and prioritize builders for bundle submission.
///
/// Scoring formula per builder:
///   score = success_rate × 0.35 + latency_score × 0.25
///         + block_share × 0.25 + confidence × 0.15
///
/// Builders below `MIN_BUILDER_SCORE` are added to `skip_indices`.
pub struct BuilderRouter;

impl BuilderRouter {
    /// Produce a routing plan for the given set of direct builder URLs.
    pub fn plan_routing(reputation: &RelayReputationManager, builder_urls: &[&str]) -> RoutingPlan {
        let all_stats = reputation.get_all_stats();
        let mut rankings: Vec<BuilderRanking> = Vec::with_capacity(builder_urls.len());
        let mut skip_indices: Vec<usize> = Vec::new();

        for (i, &url) in builder_urls.iter().enumerate() {
            let name = short_name(url);
            let block_share = get_block_share(url);

            let (success_rate, avg_lat, confidence) = match all_stats.get(url) {
                Some(s) => {
                    let total = s.success_count + s.fail_count;
                    let conf = if total >= 20 {
                        s.success_rate
                    } else if total >= 5 {
                        0.5 + s.success_rate * 0.5
                    } else {
                        0.7 // New builder — optimistic default
                    };
                    (s.success_rate, s.avg_latency_ms, conf)
                }
                None => (1.0, 0, 0.7),
            };

            // Latency score: no data → 0.5, otherwise linear 1.0 @ 0ms → 0.0 @ 1000ms+
            let latency_score = if avg_lat == 0 {
                0.5
            } else {
                (1.0 - avg_lat as f64 / MAX_LATENCY_MS).max(0.0)
            };

            let score = success_rate * W_SUCCESS_RATE
                + latency_score * W_LATENCY
                + block_share * W_BLOCK_SHARE
                + confidence * W_CONFIDENCE;

            if score < MIN_BUILDER_SCORE {
                skip_indices.push(i);
            }

            rankings.push(BuilderRanking {
                name,
                score,
                success_rate,
                avg_latency_ms: avg_lat,
                block_share,
            });
        }

        // Sort by score descending (best builder first)
        rankings.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Bribe adjustment based on builder health ratio
        let active = builder_urls.len() - skip_indices.len();
        let total = builder_urls.len().max(1);
        let healthy_ratio = active as f64 / total as f64;
        let bribe_adjustment = if healthy_ratio >= 0.8 {
            -2 // Most builders healthy — slight savings
        } else if healthy_ratio >= 0.5 {
            0 // Normal coverage
        } else {
            3 // Many builders down — bid higher to compensate
        };

        // Telemetry
        let selected: Vec<String> = rankings
            .iter()
            .filter(|r| r.score >= MIN_BUILDER_SCORE)
            .map(|r| format!("{}({:.0}%)", r.name, r.score * 100.0))
            .collect();
        let skipped: Vec<String> = rankings
            .iter()
            .filter(|r| r.score < MIN_BUILDER_SCORE)
            .map(|r| format!("{}({:.0}%)", r.name, r.score * 100.0))
            .collect();

        info!(
            "[ROUTE] send={}/{} healthy={:.0}% bribe_adj={:+}% | select=[{}] skip=[{}]",
            active,
            total,
            healthy_ratio * 100.0,
            bribe_adjustment,
            selected.join(", "),
            if skipped.is_empty() {
                "none".to_string()
            } else {
                skipped.join(", ")
            },
        );

        RoutingPlan {
            ranked: rankings,
            skip_indices,
            bribe_adjustment,
        }
    }

    /// Quick bribe adjustment without full routing plan.
    /// Returns recommended adjustment (-2 to +3) based on builder health.
    pub fn quick_bribe_adjustment(
        reputation: &RelayReputationManager,
        builder_urls: &[&str],
    ) -> i8 {
        let mut healthy = 0usize;
        for &url in builder_urls {
            if reputation.is_available(url) {
                let rate = reputation.get_success_rate(url);
                if rate >= 0.3 {
                    healthy += 1;
                }
            }
        }
        let ratio = healthy as f64 / builder_urls.len().max(1) as f64;
        if ratio >= 0.8 {
            -2
        } else if ratio >= 0.5 {
            0
        } else {
            3
        }
    }
}

fn short_name(url: &str) -> String {
    url.split("//")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap_or(url)
        .to_string()
}
