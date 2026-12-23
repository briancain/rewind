//! Checks on the "up next" rail and catalog's `GET /videos?ids=` (docs/DESIGN.md §10.21): every
//! video either hands out must be published and public when an anonymous caller asks catalog,
//! and the private and unlisted fixtures must never appear.

use aws_sdk_dynamodb::Client as DynamoClient;

use crate::assertions::expect_status;
use crate::client::RewindClient;
use crate::config::Fixtures;
use crate::models::{Rail, VideoBatch, VideoView};
use crate::seed;

pub use shared::video::RECOMMENDATIONS_TRENDING_CONSIDERED;

/// The rail for `anchor`, called with `token` when given (it must make no difference).
pub async fn fetch(
    client: &RewindClient,
    anchor: &str,
    token: Option<&str>,
) -> Result<Rail, String> {
    let url = format!(
        "{}/recommendations?video_id={anchor}&limit=12",
        client.endpoints.recommendations
    );
    let resp = client.get(&url, token).await?;
    expect_status(resp.status, 200, "recommendations")?;
    resp.json()
}

/// Not degraded, never the anchor, no repeats, and each video published and public by catalog's
/// anonymous `GET /videos/{id}`.
pub async fn check(client: &RewindClient, anchor: &str, rail: &Rail) -> Result<(), String> {
    if rail.degraded {
        return Err("recommendations: degraded (a source failed)".into());
    }
    let mut seen = std::collections::HashSet::new();
    for v in &rail.videos {
        if v.video_id == anchor {
            return Err(format!("recommendations: returned the anchor {anchor}"));
        }
        if !seen.insert(v.video_id.as_str()) {
            return Err(format!("recommendations: {} twice", v.video_id));
        }
        let url = format!("{}/videos/{}", client.endpoints.catalog, v.video_id);
        let resp = client.get(&url, None).await?;
        expect_status(resp.status, 200, "catalog get of a recommended video")?;
        let video: VideoView = resp.json()?;
        if video.status != "published" || video.visibility != "public" {
            return Err(format!(
                "recommendations: {} is {}/{}",
                v.video_id, video.status, video.visibility
            ));
        }
    }
    Ok(())
}

/// Fail if the rail names a fixture.
pub fn exclude_fixtures(rail: &Rail, fixtures: &Fixtures, what: &str) -> Result<(), String> {
    match rail
        .videos
        .iter()
        .find(|v| fixtures.ids().contains(&v.video_id.as_str()))
    {
        Some(v) => Err(format!("{what}: returned fixture {}", v.video_id)),
        None => Ok(()),
    }
}

/// The ids catalog's `GET /videos?ids=` returns for `ids`, asked anonymously.
pub async fn batch(client: &RewindClient, ids: &[&str]) -> Result<Vec<String>, String> {
    let url = format!("{}/videos?ids={}", client.endpoints.catalog, ids.join(","));
    let resp = client.get(&url, None).await?;
    expect_status(resp.status, 200, "catalog /videos?ids=")?;
    let body: VideoBatch = resp.json()?;
    for v in &body.videos {
        if v.status != "published" || v.visibility != "public" {
            return Err(format!(
                "catalog /videos?ids=: {} is {}/{}",
                v.video_id, v.status, v.visibility
            ));
        }
    }
    Ok(body.videos.into_iter().map(|v| v.video_id).collect())
}

/// Why the fixture checks can't run, or `Ok` when both fixtures are as expected: the unlisted one
/// readable by link as published and unlisted, the private one published and private in the table.
/// A missing fixture (a deep run hasn't written it yet) skips the checks rather than passing them.
pub async fn fixtures_ready(
    client: &RewindClient,
    db: &DynamoClient,
    fixtures: &Fixtures,
) -> Result<(), String> {
    let url = format!("{}/videos/{}", client.endpoints.catalog, fixtures.unlisted);
    let resp = client.get(&url, None).await?;
    if resp.status != 200 {
        return Err(format!("unlisted fixture: catalog says {}", resp.status));
    }
    let video: VideoView = resp.json()?;
    if (video.status.as_str(), video.visibility.as_str()) != ("published", "unlisted") {
        return Err(format!(
            "unlisted fixture is {}/{}",
            video.status, video.visibility
        ));
    }
    match seed::video_state(db, &fixtures.private).await? {
        Some((status, visibility)) if status == "published" && visibility == "private" => Ok(()),
        Some((status, visibility)) => Err(format!("private fixture is {status}/{visibility}")),
        None => Err("private fixture not written yet".into()),
    }
}

/// Whether either fixture is among the trending entries the rail considers.
pub fn fixture_in_trending(trending: &[String], fixtures: &Fixtures) -> bool {
    trending
        .iter()
        .take(RECOMMENDATIONS_TRENDING_CONSIDERED)
        .any(|id| fixtures.ids().contains(&id.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RailVideo;

    fn fixtures() -> Fixtures {
        Fixtures {
            private: "p".into(),
            unlisted: "u".into(),
        }
    }

    #[test]
    fn a_fixture_counts_only_within_the_considered_entries() {
        let mut trending: Vec<String> = (0..RECOMMENDATIONS_TRENDING_CONSIDERED)
            .map(|i| format!("v{i}"))
            .collect();
        assert!(!fixture_in_trending(&trending, &fixtures()));
        trending.push("p".into());
        assert!(!fixture_in_trending(&trending, &fixtures()));
        trending.insert(0, "u".into());
        assert!(fixture_in_trending(&trending, &fixtures()));
    }

    #[test]
    fn exclude_fixtures_names_the_leak() {
        let rail = |ids: &[&str]| Rail {
            videos: ids
                .iter()
                .map(|id| RailVideo {
                    video_id: id.to_string(),
                    reason: "trending".into(),
                })
                .collect(),
            degraded: false,
        };
        assert!(exclude_fixtures(&rail(&["a", "b"]), &fixtures(), "x").is_ok());
        let err = exclude_fixtures(&rail(&["a", "p"]), &fixtures(), "x").unwrap_err();
        assert!(err.contains("fixture p"), "{err}");
    }
}
