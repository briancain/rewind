//! Pure assertion + decision helpers. No I/O — every function here is deterministic and
//! unit-tested, so the canary's correctness logic is verified without a network or AWS.

use std::collections::HashSet;
use std::net::IpAddr;

use crate::models::{SearchResponse, Stats};

/// A canary assertion failure. Stringly-typed to match the convention used across the other
/// services' async paths (`search`, `delete-cleanup`).
pub type CanaryResult<T> = Result<T, String>;

/// Assert an HTTP status equals the expected value.
pub fn expect_status(actual: u16, expected: u16, ctx: &str) -> CanaryResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{ctx}: expected HTTP {expected}, got {actual}"))
    }
}

/// Assert an HTTP status is one of `allowed`.
pub fn expect_status_in(actual: u16, allowed: &[u16], ctx: &str) -> CanaryResult<()> {
    if allowed.contains(&actual) {
        Ok(())
    } else {
        Err(format!(
            "{ctx}: expected HTTP one of {allowed:?}, got {actual}"
        ))
    }
}

/// Assert a status is a *client* error (4xx), explicitly failing on a 5xx.
///
/// Guards the platform's error contract from the outside: malformed caller input must map to a 4xx,
/// so a 5xx keeps meaning "unexpected fault" and the per-service 5xx alarms stay trustworthy
/// (DESIGN §10.10). Unit tests cover the pure validators, but only a blackbox probe catches a
/// handler that stopped calling one — or a new unguarded field.
pub fn expect_client_error(actual: u16, ctx: &str) -> CanaryResult<()> {
    if (400..500).contains(&actual) {
        Ok(())
    } else if actual >= 500 {
        Err(format!(
            "{ctx}: malformed input returned HTTP {actual} — a client error must not surface as a \
             server error"
        ))
    } else {
        Err(format!(
            "{ctx}: malformed input was accepted with HTTP {actual}, expected a 4xx"
        ))
    }
}

/// The cookies the content CDN requires on every request for a video (CloudFront custom policy).
pub const CDN_COOKIES: [&str; 3] = [
    "CloudFront-Policy",
    "CloudFront-Signature",
    "CloudFront-Key-Pair-Id",
];

/// Assert every CDN cookie is among `set_cookies` (each a `name=value` pair) with a non-empty value.
pub fn assert_cdn_cookies(set_cookies: &[String], ctx: &str) -> CanaryResult<()> {
    let missing: Vec<&str> = CDN_COOKIES
        .iter()
        .copied()
        .filter(|name| {
            !set_cookies.iter().any(|c| {
                c.split_once('=')
                    .is_some_and(|(n, v)| n == *name && !v.is_empty())
            })
        })
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{ctx}: missing CDN cookies {missing:?}; the CDN will refuse this video"
        ))
    }
}

/// A `Cookie` request header carrying `set_cookies` (each a `name=value` pair).
pub fn cookie_header(set_cookies: &[String]) -> String {
    set_cookies.join("; ")
}

/// Assert a value is non-empty (e.g. a returned token or URL).
pub fn expect_non_empty(value: &str, ctx: &str) -> CanaryResult<()> {
    if value.trim().is_empty() {
        Err(format!("{ctx}: expected a non-empty value"))
    } else {
        Ok(())
    }
}

/// Assert two strings are equal.
pub fn expect_eq(actual: &str, expected: &str, ctx: &str) -> CanaryResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{ctx}: expected {expected:?}, got {actual:?}"))
    }
}

/// True if the search response contains a hit for the given video id.
pub fn search_contains(resp: &SearchResponse, video_id: &str) -> bool {
    resp.results.iter().any(|h| h.video_id == video_id)
}

/// Assert the search response is usable for the shallow tier: it must have a coherent shape, and —
/// when `expect_hit` is set — at least one result for the queried term.
pub fn assert_search(resp: &SearchResponse, expect_hit: bool, ctx: &str) -> CanaryResult<()> {
    if expect_hit && resp.results.is_empty() {
        return Err(format!(
            "{ctx}: expected at least one search result, got 0 (total={})",
            resp.total
        ));
    }
    Ok(())
}

/// Assert that the latency-routed public hostname resolved to the *same* ALB as this region's
/// region-pinned hostname — i.e. Route 53 latency routing kept this region's traffic in-region.
///
/// `latency_ips` are the freshly-resolved A-records of a latency-routed host (the wildcard/apex —
/// what a user in this region hits); `region_ips` are those of `<region>.<domain>`, a plain alias
/// to *this* region's ALB (the ground truth). When routing is correct both alias the same ALB, so
/// the sets intersect; a disjoint result means the latency record sent us to the other region's
/// ALB (a routing regression). Intersection — not equality — tolerates DNS returning rotated or
/// partial subsets of the ALB's address pool between the two lookups.
pub fn assert_routed_in_region(
    latency_ips: &HashSet<IpAddr>,
    region_ips: &HashSet<IpAddr>,
    ctx: &str,
) -> CanaryResult<()> {
    if latency_ips.is_empty() {
        return Err(format!("{ctx}: latency host resolved to no addresses"));
    }
    if region_ips.is_empty() {
        return Err(format!(
            "{ctx}: region-pinned host resolved to no addresses"
        ));
    }
    if latency_ips.is_disjoint(region_ips) {
        return Err(format!(
            "{ctx}: latency-routed host did not resolve to this region's ALB \
             (latency={latency_ips:?}, region-pinned={region_ips:?}) — possible mis-routing"
        ));
    }
    Ok(())
}

/// Assert the social stats reflect the deep tier's interactions (at least one like, one comment,
/// one view were recorded on the seeded video).
pub fn assert_engaged_stats(stats: &Stats, ctx: &str) -> CanaryResult<()> {
    let mut problems = Vec::new();
    if stats.likes < 1 {
        problems.push(format!("likes={} (<1)", stats.likes));
    }
    if stats.comment_count < 1 {
        problems.push(format!("comment_count={} (<1)", stats.comment_count));
    }
    if stats.views < 1 {
        problems.push(format!("views={} (<1)", stats.views));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{ctx}: {}", problems.join(", ")))
    }
}

/// Tally of a deleted video's remaining dependent resources. Every field must be zero (and the
/// stats row absent) for the cascade to be considered complete.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub comments: usize,
    pub reactions: usize,
    pub comment_reactions: usize,
    pub view_history: usize,
    pub transcode_jobs: usize,
    pub stats_present: bool,
    pub videos_objects: usize,
    pub raw_objects: usize,
}

impl CleanupReport {
    /// True once nothing dependent on the video remains.
    pub fn is_clean(&self) -> bool {
        self.comments == 0
            && self.reactions == 0
            && self.comment_reactions == 0
            && self.view_history == 0
            && self.transcode_jobs == 0
            && !self.stats_present
            && self.videos_objects == 0
            && self.raw_objects == 0
    }

    /// Human-readable list of what is still lingering (for the failure message / logs).
    pub fn remaining(&self) -> String {
        let mut parts = Vec::new();
        if self.comments > 0 {
            parts.push(format!("comments={}", self.comments));
        }
        if self.reactions > 0 {
            parts.push(format!("reactions={}", self.reactions));
        }
        if self.comment_reactions > 0 {
            parts.push(format!("comment_reactions={}", self.comment_reactions));
        }
        if self.view_history > 0 {
            parts.push(format!("view_history={}", self.view_history));
        }
        if self.transcode_jobs > 0 {
            parts.push(format!("transcode_jobs={}", self.transcode_jobs));
        }
        if self.stats_present {
            parts.push("video_stats=present".to_string());
        }
        if self.videos_objects > 0 {
            parts.push(format!("videos_s3={}", self.videos_objects));
        }
        if self.raw_objects > 0 {
            parts.push(format!("raw_s3={}", self.raw_objects));
        }
        if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Assert `GET /users?ids=` answered for the feed's channels: every channel resolves to a non-blank
/// name, and each entry carries only the public fields (no email or password hash leaks out).
/// `users` is the raw `users` array, so an unexpected extra field is visible.
pub fn assert_batch_users(
    channel_ids: &[String],
    users: &[serde_json::Value],
    ctx: &str,
) -> CanaryResult<()> {
    let mut problems = Vec::new();
    for user in users {
        let mut fields: Vec<&str> = user
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        fields.sort_unstable();
        if fields != ["display_name", "user_id"] {
            problems.push(format!("non-public fields {fields:?}"));
        }
    }
    for id in channel_ids {
        let name = users
            .iter()
            .find(|u| u["user_id"] == id.as_str())
            .and_then(|u| u["display_name"].as_str());
        match name {
            Some(n) if !n.trim().is_empty() => {}
            Some(_) => problems.push(format!("blank name for {id}")),
            None => problems.push(format!("no entry for {id}")),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{ctx}: {}", problems.join(", ")))
    }
}

/// Assert `GET /stats?ids=` returned exactly one entry per requested video, in request order.
pub fn assert_batch_stats(
    video_ids: &[String],
    returned: &[String],
    ctx: &str,
) -> CanaryResult<()> {
    if returned == video_ids {
        Ok(())
    } else {
        Err(format!("{ctx}: asked for {video_ids:?}, got {returned:?}"))
    }
}

/// Distinct ids in first-seen order (the feed lists a channel once per video).
pub fn distinct(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{SearchHit, SearchResponse};

    #[test]
    fn batch_users_passes_when_every_channel_resolves_with_public_fields() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let users = vec![
            serde_json::json!({"user_id": "b", "display_name": "Bob"}),
            serde_json::json!({"user_id": "a", "display_name": "Al"}),
        ];
        assert!(assert_batch_users(&ids, &users, "u").is_ok());
    }

    #[test]
    fn batch_users_fails_on_a_missing_or_blank_channel() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let users = vec![serde_json::json!({"user_id": "a", "display_name": " "})];
        let err = assert_batch_users(&ids, &users, "u").unwrap_err();
        assert!(err.contains("blank name for a"), "{err}");
        assert!(err.contains("no entry for b"), "{err}");
    }

    #[test]
    fn batch_users_fails_when_a_private_field_leaks() {
        let ids = vec!["a".to_string()];
        let users = vec![serde_json::json!({"user_id": "a", "display_name": "Al", "email": "a@x"})];
        assert!(assert_batch_users(&ids, &users, "u")
            .unwrap_err()
            .contains("non-public fields"));
    }

    #[test]
    fn batch_stats_requires_one_entry_per_video_in_order() {
        let ids = vec!["v1".to_string(), "v2".to_string()];
        assert!(assert_batch_stats(&ids, &ids, "s").is_ok());
        let swapped = vec!["v2".to_string(), "v1".to_string()];
        assert!(assert_batch_stats(&ids, &swapped, "s").is_err());
        assert!(assert_batch_stats(&ids, &ids[..1], "s").is_err());
    }

    #[test]
    fn distinct_keeps_first_seen_order() {
        let got = distinct(["b", "a", "b", "c"].map(String::from));
        assert_eq!(got, vec!["b", "a", "c"]);
    }

    #[test]
    fn expect_status_ok_and_err() {
        assert!(expect_status(200, 200, "ctx").is_ok());
        let err = expect_status(500, 200, "register").unwrap_err();
        assert!(err.contains("expected HTTP 200"));
        assert!(err.contains("got 500"));
    }

    #[test]
    fn expect_status_in_matches_any() {
        assert!(expect_status_in(204, &[200, 204], "ctx").is_ok());
        assert!(expect_status_in(403, &[200, 204], "ctx").is_err());
    }

    #[test]
    fn expect_client_error_accepts_any_4xx() {
        for status in [400, 401, 403, 404, 409, 422, 429] {
            assert!(
                expect_client_error(status, "ctx").is_ok(),
                "HTTP {status} should count as a client error"
            );
        }
    }

    #[test]
    fn expect_client_error_rejects_5xx_with_a_pointed_message() {
        let err = expect_client_error(500, "identity /login blank email").unwrap_err();
        assert!(err.contains("must not surface as a server error"));
        assert!(err.contains("HTTP 500"));
    }

    #[test]
    fn expect_client_error_rejects_a_success() {
        // Malformed input being *accepted* is also a regression.
        let err = expect_client_error(200, "catalog blank channel_id").unwrap_err();
        assert!(err.contains("was accepted"));
    }

    #[test]
    fn expect_non_empty_rejects_blank() {
        assert!(expect_non_empty("token", "ctx").is_ok());
        assert!(expect_non_empty("   ", "stream url").is_err());
    }

    #[test]
    fn expect_eq_reports_mismatch() {
        assert!(expect_eq("a", "a", "ctx").is_ok());
        assert!(expect_eq("a", "b", "user_id").is_err());
    }

    fn search_resp(ids: &[&str]) -> SearchResponse {
        SearchResponse {
            results: ids
                .iter()
                .map(|id| SearchHit {
                    video_id: (*id).to_string(),
                    title: String::new(),
                })
                .collect(),
            total: ids.len() as u64,
        }
    }

    #[test]
    fn search_contains_finds_id() {
        let resp = search_resp(&["v1", "v2"]);
        assert!(search_contains(&resp, "v2"));
        assert!(!search_contains(&resp, "v3"));
    }

    #[test]
    fn assert_search_requires_hit_only_when_expected() {
        let empty = search_resp(&[]);
        assert!(assert_search(&empty, true, "search").is_err());
        assert!(assert_search(&empty, false, "search").is_ok());
        let one = search_resp(&["v1"]);
        assert!(assert_search(&one, true, "search").is_ok());
    }

    #[test]
    fn routed_in_region_passes_when_ips_intersect() {
        use std::collections::HashSet;
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // Latency host returned a rotated/partial subset that still overlaps the region's ALB pool.
        let latency: HashSet<IpAddr> = [ip("10.0.1.5"), ip("10.0.2.9")].into_iter().collect();
        let region: HashSet<IpAddr> = [ip("10.0.2.9"), ip("10.0.3.1")].into_iter().collect();
        assert!(assert_routed_in_region(&latency, &region, "region-routing").is_ok());
    }

    #[test]
    fn routed_in_region_fails_when_disjoint() {
        use std::collections::HashSet;
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // Latency host resolved entirely to the *other* region's ALB.
        let latency: HashSet<IpAddr> = [ip("52.10.0.1")].into_iter().collect();
        let region: HashSet<IpAddr> = [ip("3.20.0.1")].into_iter().collect();
        let err = assert_routed_in_region(&latency, &region, "region-routing").unwrap_err();
        assert!(err.contains("did not resolve to this region's ALB"));
    }

    #[test]
    fn routed_in_region_fails_on_empty_resolution() {
        use std::collections::HashSet;
        use std::net::IpAddr;
        let some: HashSet<IpAddr> = ["10.0.0.1".parse().unwrap()].into_iter().collect();
        let empty: HashSet<IpAddr> = HashSet::new();
        assert!(assert_routed_in_region(&empty, &some, "region-routing")
            .unwrap_err()
            .contains("latency host resolved to no addresses"));
        assert!(assert_routed_in_region(&some, &empty, "region-routing")
            .unwrap_err()
            .contains("region-pinned host resolved to no addresses"));
    }

    #[test]
    fn assert_engaged_stats_requires_all_three() {
        let good = Stats {
            likes: 1,
            dislikes: 0,
            views: 1,
            comment_count: 1,
        };
        assert!(assert_engaged_stats(&good, "stats").is_ok());

        let no_likes = Stats {
            likes: 0,
            dislikes: 0,
            views: 5,
            comment_count: 2,
        };
        let err = assert_engaged_stats(&no_likes, "stats").unwrap_err();
        assert!(err.contains("likes=0"));
    }

    fn cookies(pairs: &[&str]) -> Vec<String> {
        pairs.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn cdn_cookies_all_present_pass() {
        let c = cookies(&[
            "CloudFront-Policy=p",
            "CloudFront-Signature=s",
            "CloudFront-Key-Pair-Id=k",
        ]);
        assert!(assert_cdn_cookies(&c, "stream-url").is_ok());
    }

    #[test]
    fn cdn_cookies_none_fails_naming_all_three() {
        let err = assert_cdn_cookies(&[], "stream-url").unwrap_err();
        for name in CDN_COOKIES {
            assert!(err.contains(name), "{err}");
        }
    }

    #[test]
    fn cdn_cookie_with_empty_value_counts_as_missing() {
        let c = cookies(&[
            "CloudFront-Policy=p",
            "CloudFront-Signature=",
            "CloudFront-Key-Pair-Id=k",
        ]);
        let err = assert_cdn_cookies(&c, "stream-url").unwrap_err();
        assert!(err.contains("CloudFront-Signature"));
        assert!(!err.contains("CloudFront-Policy"));
    }

    #[test]
    fn cookie_header_joins_pairs() {
        assert_eq!(cookie_header(&cookies(&["a=1", "b=2"])), "a=1; b=2");
    }

    #[test]
    fn cleanup_report_default_is_clean() {
        assert!(CleanupReport::default().is_clean());
        assert_eq!(CleanupReport::default().remaining(), "none");
    }

    #[test]
    fn cleanup_report_dirty_when_anything_remains() {
        let r = CleanupReport {
            comments: 2,
            stats_present: true,
            ..Default::default()
        };
        assert!(!r.is_clean());
        let remaining = r.remaining();
        assert!(remaining.contains("comments=2"));
        assert!(remaining.contains("video_stats=present"));
    }

    #[test]
    fn cleanup_report_clean_with_zero_counts_and_absent_stats() {
        let r = CleanupReport {
            stats_present: false,
            ..Default::default()
        };
        assert!(r.is_clean());
    }
}
