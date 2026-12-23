//! Shallow tier: hourly, read-only, no writes, no teardown. Health endpoints +
//! public feed + the batch name/stats reads the list pages use + one public video played through
//! the content CDN + a search query against the existing real videos + an error-contract probe
//! (malformed input must be 4xx, not 5xx) + the up next rail and catalog's batch check, against the
//! private and unlisted fixtures the deep tier writes + a ping through RabbitMQ. The cheap
//! liveness/correctness signal — safe to run frequently.

use std::time::Instant;

use crate::assertions::{
    assert_batch_stats, assert_batch_users, assert_cdn_cookies, assert_routed_in_region,
    assert_search, cookie_header, distinct, expect_client_error, expect_status, expect_status_in,
};
use crate::client::RewindClient;
use crate::config::CanaryConfig;
use crate::dns::resolve_ips;
use crate::models::{BatchStats, BatchUsers, Feed, SearchResponse, StreamUrl};
use crate::report::RunReport;

pub async fn run(
    client: &RewindClient,
    db: &aws_sdk_dynamodb::Client,
    cfg: &CanaryConfig,
) -> RunReport {
    let mut report = RunReport::new("shallow");

    // 1. Health of every public service.
    for (name, base) in client.endpoints.all() {
        let url = format!("{base}/health");
        let start = Instant::now();
        let result = match client.get(&url, None).await {
            Ok(resp) => expect_status(resp.status, 200, &format!("{name} /health")),
            Err(e) => Err(e),
        };
        report.record(format!("health:{name}"), start.elapsed(), result);
    }

    // 2. Public feed returns a well-formed list.
    let feed = {
        let url = format!("{}/videos/feed", client.endpoints.catalog);
        let start = Instant::now();
        let result: Result<Feed, String> = async {
            let resp = client.get(&url, None).await?;
            expect_status(resp.status, 200, "catalog /videos/feed")?;
            resp.json::<Feed>()
        }
        .await;
        let recorded = result.as_ref().map(|_| ()).map_err(Clone::clone);
        report.record("feed", start.elapsed(), recorded);
        result.ok()
    };

    // 2b. The batch reads the list pages use: one call for every feed channel's name and one for
    //     every feed video's stats. Read-only. Skipped when the feed itself failed (already recorded).
    if let Some(feed) = &feed {
        let start = Instant::now();
        let result = check_batch_reads(client, feed).await;
        report.record("batch-reads", start.elapsed(), result);
    }

    // 2c. Playback through the content CDN (cloud-only): the first public feed video's stream URL
    //     must carry the CDN cookies, and its playlist must load with them and be refused without
    //     them. Health and stream-url 200s can't see a CDN that refuses every video. Read-only.
    if cfg.check_cdn_playback {
        // The canary's own videos have no media to play.
        if let Some(video) = feed
            .as_ref()
            .and_then(|f| f.videos.iter().find(|v| v.genre != "canary"))
        {
            let start = Instant::now();
            let result = check_cdn_playback(client, cfg, &video.video_id).await;
            report.record("cdn-playback", start.elapsed(), result);
        }
    }

    // 3. Search query path (against the stable, pre-existing public videos).
    {
        let url = format!(
            "{}/search?q={}",
            client.endpoints.search,
            urlencode(&cfg.search_term)
        );
        let start = Instant::now();
        let result: Result<(), String> = async {
            let resp = client.get(&url, None).await?;
            expect_status(resp.status, 200, "search /search")?;
            let body: SearchResponse = resp.json()?;
            assert_search(&body, cfg.search_expect_hit, "search /search")
        }
        .await;
        report.record("search", start.elapsed(), result);
    }

    // 4. Error-contract probe: malformed input must come back 4xx, never 5xx. Two shapes on two
    //    services — a blank JSON body field and a blank query param — both of which land in a
    //    DynamoDB key position, which is where an unvalidated empty string turns into a 500 and
    //    pollutes the per-service 5xx alarms. Writes nothing (both requests fail validation before
    //    any mutation), so it stays safe for the read-only tier.
    {
        let start = Instant::now();
        let result: Result<(), String> = async {
            let login = client
                .post(
                    &format!("{}/login", client.endpoints.identity),
                    None,
                    Some(serde_json::json!({ "email": "", "password": "x" })),
                )
                .await?;
            expect_client_error(login.status, "identity /login (blank email)")?;

            let list = client
                .get(
                    &format!("{}/videos?channel_id=", client.endpoints.catalog),
                    None,
                )
                .await?;
            expect_client_error(list.status, "catalog /videos (blank channel_id)")?;

            // More ids than one batch read allows must be refused, not truncated or a 5xx.
            let too_many: Vec<String> = (0..=MAX_BATCH_IDS).map(|i| format!("x{i}")).collect();
            let batch = client
                .get(
                    &format!(
                        "{}/users?ids={}",
                        client.endpoints.identity,
                        too_many.join(",")
                    ),
                    None,
                )
                .await?;
            expect_client_error(batch.status, "identity /users (over the id limit)")?;
            let videos = client
                .get(
                    &format!(
                        "{}/videos?ids={}",
                        client.endpoints.catalog,
                        too_many.join(",")
                    ),
                    None,
                )
                .await?;
            expect_client_error(videos.status, "catalog /videos?ids= (over the id limit)")?;

            // Session introspection is for the other services only, and the canary isn't one of
            // them: it must be refused. In the mesh, identity's sidecar refuses it (403, the canary
            // isn't a listed caller); without the mesh, identity does (401, no caller credential).
            let introspect = client
                .post(
                    &format!("{}/internal/introspect", client.endpoints.identity),
                    None,
                    None,
                )
                .await?;
            expect_status_in(
                introspect.status,
                &[401, 403],
                "identity /internal/introspect (not a listed caller)",
            )
        }
        .await;
        report.record("input-validation", start.elapsed(), result);
    }

    // 5. Region routing (cloud-only): from inside this region, the latency-routed public host must
    //    resolve to THIS region's own ALB — i.e. the same address pool as the region-pinned host
    //    `<region>.<domain>`. A disjoint result means Route 53 latency routing sent this region's
    //    traffic to the other region's ALB (a regression). Skipped locally (no public latency
    //    records under dev.sh) and when CANARY_CHECK_REGION_ROUTING is off.
    if cfg.check_region_routing {
        if let (Some(latency_host), Some(region_host)) =
            (cfg.latency_host(), cfg.region_pinned_host())
        {
            let start = Instant::now();
            let result: Result<(), String> = async {
                let latency_ips = resolve_ips(&latency_host).await?;
                let region_ips = resolve_ips(&region_host).await?;
                assert_routed_in_region(
                    &latency_ips,
                    &region_ips,
                    &format!("region-routing ({latency_host} -> {})", cfg.region),
                )
            }
            .await;
            report.record("region-routing", start.elapsed(), result);
        }
    }

    // 5b. The up next rail and catalog's batch check (docs/DESIGN.md §10.21). Read-only.
    if let Some(anchor) = feed
        .as_ref()
        .and_then(|f| f.videos.iter().find(|v| v.genre != "canary"))
        .map(|v| v.video_id.clone())
    {
        check_recommendations(client, db, cfg, &anchor, &mut report).await;
    }

    // 6. RabbitMQ end to end (when configured): publish the canary's own ping with a confirm and
    //    read it back from the event log. Writes nothing the services act on.
    if let Some(events) = &cfg.events {
        let start = Instant::now();
        let result: Result<(), String> = async {
            let log = crate::events::EventLog::open(events).await?;
            let outcome = async {
                let id = log.ping(&cfg.region).await?;
                log.wait_for(crate::events::PING, |e| e.id == id)
                    .await
                    .map(|_| ())
            }
            .await;
            log.close().await;
            outcome
        }
        .await;
        report.record("events", start.elapsed(), result);
    }

    report
}

/// The rail anchored on a real feed video; then, when the fixtures are in place, that neither
/// catalog's batch read nor the rail ever hands one out, including when one is in trending.
async fn check_recommendations(
    client: &RewindClient,
    db: &aws_sdk_dynamodb::Client,
    cfg: &CanaryConfig,
    anchor: &str,
    report: &mut RunReport,
) {
    let start = Instant::now();
    let rail = crate::rail::fetch(client, anchor, None).await;
    let result = match &rail {
        Ok(rail) if rail.videos.is_empty() => Err("recommendations: empty rail".to_string()),
        Ok(rail) => crate::rail::check(client, anchor, rail).await,
        Err(e) => Err(e.clone()),
    };
    report.record("recommendations", start.elapsed(), result);

    const STEPS: [&str; 3] = [
        "catalog-batch",
        "recommendations-fixtures",
        "recommendations-trending",
    ];
    let Some(fixtures) = &cfg.fixtures else {
        for name in STEPS {
            report.skip(name, "fixtures not configured");
        }
        return;
    };
    if let Err(reason) = crate::rail::fixtures_ready(client, db, fixtures).await {
        for name in STEPS {
            report.skip(name, reason.clone());
        }
        return;
    }

    let start = Instant::now();
    let random = uuid::Uuid::new_v4().to_string();
    let result = async {
        let ids = [anchor, &fixtures.private, &fixtures.unlisted, &random];
        let got = crate::rail::batch(client, &ids).await?;
        if got != [anchor] {
            return Err(format!(
                "catalog /videos?ids=: expected only {anchor}, got {got:?}"
            ));
        }
        Ok(())
    }
    .await;
    report.record("catalog-batch", start.elapsed(), result);

    let start = Instant::now();
    let result = async {
        for fixture in fixtures.ids() {
            let rail = crate::rail::fetch(client, fixture, None).await?;
            crate::rail::exclude_fixtures(&rail, fixtures, "recommendations on a fixture")?;
            if rail.videos.iter().any(|v| v.reason == "channel") {
                return Err(format!(
                    "recommendations on fixture {fixture}: answered from its channel"
                ));
            }
        }
        Ok(())
    }
    .await;
    report.record("recommendations-fixtures", start.elapsed(), result);

    match crate::seed::trending_ids(db, &cfg.region).await {
        Ok(trending) if crate::rail::fixture_in_trending(&trending, fixtures) => {
            let start = Instant::now();
            let result = async {
                let rail = crate::rail::fetch(client, anchor, None).await?;
                crate::rail::exclude_fixtures(
                    &rail,
                    fixtures,
                    "recommendations with a fixture trending",
                )
            }
            .await;
            report.record("recommendations-trending", start.elapsed(), result);
        }
        Ok(_) => report.skip(
            "recommendations-trending",
            "no fixture in this Region's trending yet",
        ),
        Err(e) => report.record(
            "recommendations-trending",
            std::time::Duration::ZERO,
            Err(e),
        ),
    }
}

/// The services' per-request id limit for batch reads (one DynamoDB `BatchGetItem`).
const MAX_BATCH_IDS: usize = 100;

/// Call both batch-read endpoints with the feed's ids and check the answers.
async fn check_batch_reads(client: &RewindClient, feed: &Feed) -> Result<(), String> {
    let video_ids: Vec<String> = feed
        .videos
        .iter()
        .take(MAX_BATCH_IDS)
        .map(|v| v.video_id.clone())
        .collect();
    let channel_ids = distinct(
        feed.videos
            .iter()
            .take(MAX_BATCH_IDS)
            .map(|v| v.channel_id.clone())
            .filter(|c| !c.is_empty()),
    );

    let users_url = format!(
        "{}/users?ids={}",
        client.endpoints.identity,
        ids_param(&channel_ids)
    );
    let resp = client.get(&users_url, None).await?;
    expect_status(resp.status, 200, "identity /users?ids=")?;
    let users: BatchUsers = resp.json()?;
    assert_batch_users(&channel_ids, &users.users, "identity /users?ids=")?;
    assert_feed_enriched(feed, &users.users)?;

    let stats_url = format!(
        "{}/stats?ids={}",
        client.endpoints.social,
        ids_param(&video_ids)
    );
    let resp = client.get(&stats_url, None).await?;
    expect_status(resp.status, 200, "social /stats?ids=")?;
    let stats: BatchStats = resp.json()?;
    let returned: Vec<String> = stats.stats.into_iter().map(|s| s.video_id).collect();
    assert_batch_stats(&video_ids, &returned, "social /stats?ids=")
}

/// The catalog calls identity and social for the feed: it must not be degraded, every video must
/// carry a view count, and every channel identity knows must carry that name.
fn assert_feed_enriched(feed: &Feed, users: &[serde_json::Value]) -> Result<(), String> {
    if feed.degraded {
        return Err(
            "catalog /videos/feed: degraded (a lookup to identity or social failed)".into(),
        );
    }
    let names: std::collections::HashMap<&str, &str> = users
        .iter()
        .filter_map(|u| Some((u["user_id"].as_str()?, u["display_name"].as_str()?)))
        .collect();
    for v in &feed.videos {
        if v.views.is_none() {
            return Err(format!(
                "catalog /videos/feed: {} has no view count",
                v.video_id
            ));
        }
        if let Some(expected) = names.get(v.channel_id.as_str()) {
            if v.channel_name.as_deref() != Some(*expected) {
                return Err(format!(
                    "catalog /videos/feed: {} channel name {:?}, identity says {expected:?}",
                    v.video_id, v.channel_name
                ));
            }
        }
    }
    Ok(())
}

/// Get a public video's stream URL anonymously, then fetch its playlist from the CDN with and
/// without the cookies that came back.
async fn check_cdn_playback(
    client: &RewindClient,
    cfg: &CanaryConfig,
    video_id: &str,
) -> Result<(), String> {
    let url = format!(
        "{}/videos/{}/stream-url",
        client.endpoints.streaming,
        urlencode(video_id)
    );
    let resp = client.get(&url, None).await?;
    expect_status(resp.status, 200, "streaming stream-url")?;
    let stream: StreamUrl = resp.json()?;
    if !stream.url.starts_with(cfg.cdn_base.trim_end_matches('/')) {
        return Err(format!(
            "streaming stream-url: public video {video_id} is not served from {}",
            cfg.cdn_base
        ));
    }
    assert_cdn_cookies(&resp.set_cookies, "streaming stream-url")?;

    let signed = client
        .get_with_cookie(&stream.url, &cookie_header(&resp.set_cookies))
        .await?;
    expect_status(signed.status, 200, "CDN playlist with cookies")?;

    let unsigned = client.get(&stream.url, None).await?;
    expect_status(unsigned.status, 403, "CDN playlist without cookies")
}

/// `a,b,c` with each id percent-encoded.
fn ids_param(ids: &[String]) -> String {
    ids.iter()
        .map(|id| urlencode(id))
        .collect::<Vec<_>>()
        .join(",")
}

/// Minimal percent-encoding for a query-string value (spaces and the handful of reserved chars the
/// canary's configurable search term might contain). Avoids pulling in a URL-encoding dependency.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::urlencode;

    #[test]
    fn urlencode_passes_unreserved() {
        assert_eq!(urlencode("Rewind-video_1.0~"), "Rewind-video_1.0~");
    }

    #[test]
    fn urlencode_escapes_space_and_specials() {
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
    }
}
