//! Turning the three candidate sources into one ordered list, and the last checks on catalog's
//! answer. Pure, so the ordering and every filter are unit-tested without HTTP.

use std::collections::HashSet;

use serde::Serialize;

pub use shared::video::RECOMMENDATIONS_TRENDING_CONSIDERED as TRENDING_CONSIDERED;

/// At most this many videos from the anchor's own channel, so the rail isn't one channel's list.
pub const MAX_FROM_CHANNEL: usize = 4;
/// Candidates sent to catalog's check. More than `limit` so videos that turn out not to be public
/// (trending holds private ones) still leave a full rail.
pub const MAX_CANDIDATES: usize = 60;
/// Recent videos taken from the feed.
pub const RECENT_CONSIDERED: usize = 20;

/// Why a video is on the rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Channel,
    Trending,
    Recent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub video_id: String,
    pub reason: Reason,
}

/// Round robin over channel, trending and recent, skipping the anchor and repeats. Takes at most
/// `MAX_FROM_CHANNEL` from the channel source, the first `TRENDING_CONSIDERED` trending entries and
/// the first `RECENT_CONSIDERED` recent ones, and returns at most `MAX_CANDIDATES`. The same inputs
/// always give the same list.
pub fn merge(
    anchor: Option<&str>,
    channel: &[String],
    trending: &[String],
    recent: &[String],
) -> Vec<Candidate> {
    let sources: [(Reason, Vec<&String>); 3] = [
        (
            Reason::Channel,
            channel.iter().take(MAX_FROM_CHANNEL).collect(),
        ),
        (
            Reason::Trending,
            trending.iter().take(TRENDING_CONSIDERED).collect(),
        ),
        (
            Reason::Recent,
            recent.iter().take(RECENT_CONSIDERED).collect(),
        ),
    ];
    let mut seen: HashSet<&str> = anchor.into_iter().collect();
    let mut out = Vec::new();
    let longest = sources.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
    for i in 0..longest {
        for (reason, ids) in &sources {
            if let Some(id) = ids.get(i) {
                if !id.is_empty() && seen.insert(id.as_str()) {
                    out.push(Candidate {
                        video_id: (*id).clone(),
                        reason: *reason,
                    });
                    if out.len() == MAX_CANDIDATES {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// What catalog's `?ids=` check said about one candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub video_id: String,
    pub channel_id: String,
    pub status: String,
    pub visibility: String,
}

/// Why a candidate was dropped after the check (the `reason` label of the dropped counter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Catalog didn't return it: missing, deleted, private, unlisted or not published.
    NotReturned,
    /// Catalog returned it but not as published and public. Catalog shouldn't; this is the net.
    NotPublic,
    /// Over `MAX_FROM_CHANNEL` from the anchor's channel.
    ChannelCap,
}

impl Dropped {
    pub fn label(self) -> &'static str {
        match self {
            Dropped::NotReturned => "not_returned",
            Dropped::NotPublic => "not_public",
            Dropped::ChannelCap => "channel_cap",
        }
    }
}

/// Keep the candidates catalog confirmed as published and public, in candidate order, never the
/// anchor, at most `MAX_FROM_CHANNEL` from the anchor's channel, at most `limit`. Returns the kept
/// (candidate, index into `checked`) pairs and what was dropped.
pub fn select(
    anchor: Option<&str>,
    anchor_channel: Option<&str>,
    candidates: &[Candidate],
    checked: &[Checked],
    limit: usize,
) -> (Vec<(Candidate, usize)>, Vec<Dropped>) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    let mut from_channel = 0;
    for c in candidates {
        if kept.len() == limit {
            break;
        }
        if Some(c.video_id.as_str()) == anchor {
            continue;
        }
        let Some(i) = checked.iter().position(|v| v.video_id == c.video_id) else {
            dropped.push(Dropped::NotReturned);
            continue;
        };
        let v = &checked[i];
        if v.status != "published" || v.visibility != "public" {
            dropped.push(Dropped::NotPublic);
            continue;
        }
        if anchor_channel.is_some_and(|ch| ch == v.channel_id) {
            if from_channel == MAX_FROM_CHANNEL {
                dropped.push(Dropped::ChannelCap);
                continue;
            }
            from_channel += 1;
        }
        kept.push((c.clone(), i));
    }
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}{i}")).collect()
    }

    fn checked(id: &str, channel: &str, status: &str, visibility: &str) -> Checked {
        Checked {
            video_id: id.into(),
            channel_id: channel.into(),
            status: status.into(),
            visibility: visibility.into(),
        }
    }

    #[test]
    fn round_robin_in_source_order() {
        let got = merge(None, &ids("c", 2), &ids("t", 2), &ids("r", 3));
        let order: Vec<_> = got.iter().map(|c| c.video_id.as_str()).collect();
        assert_eq!(order, ["c0", "t0", "r0", "c1", "t1", "r1", "r2"]);
        assert_eq!(got[0].reason, Reason::Channel);
        assert_eq!(got[1].reason, Reason::Trending);
        assert_eq!(got[2].reason, Reason::Recent);
    }

    #[test]
    fn drops_the_anchor_repeats_and_blanks() {
        let got = merge(
            Some("a"),
            &["a".into(), "x".into()],
            &["x".into(), "".into(), "y".into()],
            &["y".into(), "a".into(), "z".into()],
        );
        let order: Vec<_> = got.iter().map(|c| c.video_id.as_str()).collect();
        assert_eq!(order, ["x", "y", "z"]);
        assert_eq!(
            got[0].reason,
            Reason::Trending,
            "the first in round-robin order to name it wins"
        );
    }

    #[test]
    fn caps_each_source_and_the_total() {
        let got = merge(None, &ids("c", 50), &ids("t", 50), &ids("r", 50));
        assert_eq!(
            got.iter().filter(|c| c.reason == Reason::Channel).count(),
            MAX_FROM_CHANNEL
        );
        assert_eq!(
            got.iter().filter(|c| c.reason == Reason::Trending).count(),
            TRENDING_CONSIDERED
        );
        assert_eq!(
            got.iter().filter(|c| c.reason == Reason::Recent).count(),
            RECENT_CONSIDERED
        );
        assert!(got.len() <= MAX_CANDIDATES);
        let got = merge(None, &[], &ids("t", 100), &ids("r", 100));
        assert_eq!(got.len(), TRENDING_CONSIDERED + RECENT_CONSIDERED);
    }

    #[test]
    fn same_input_same_output() {
        let a = merge(Some("t3"), &ids("c", 3), &ids("t", 9), &ids("r", 9));
        let b = merge(Some("t3"), &ids("c", 3), &ids("t", 9), &ids("r", 9));
        assert_eq!(a, b);
    }

    #[test]
    fn every_source_failing_gives_nothing() {
        assert!(merge(Some("a"), &[], &[], &[]).is_empty());
    }

    #[test]
    fn select_keeps_only_published_public_in_candidate_order() {
        let candidates = merge(None, &[], &ids("t", 6), &[]);
        let checked = vec![
            checked("t5", "ch", "published", "public"),
            checked("t0", "ch", "published", "public"),
            checked("t1", "ch", "published", "private"),
            checked("t2", "ch", "published", "unlisted"),
            checked("t3", "ch", "draft", "public"),
            // t4 not returned
        ];
        let (kept, dropped) = select(None, None, &candidates, &checked, 10);
        let order: Vec<_> = kept.iter().map(|(c, _)| c.video_id.as_str()).collect();
        assert_eq!(order, ["t0", "t5"]);
        assert_eq!(
            dropped,
            [
                Dropped::NotPublic,
                Dropped::NotPublic,
                Dropped::NotPublic,
                Dropped::NotReturned
            ]
        );
    }

    #[test]
    fn select_never_returns_the_anchor_even_if_catalog_does() {
        let candidates = vec![Candidate {
            video_id: "a".into(),
            reason: Reason::Trending,
        }];
        let checked = vec![checked("a", "ch", "published", "public")];
        let (kept, _) = select(Some("a"), Some("ch"), &candidates, &checked, 10);
        assert!(kept.is_empty());
    }

    #[test]
    fn select_caps_the_anchors_channel_and_the_limit() {
        let candidates = merge(Some("a"), &[], &ids("t", 10), &[]);
        let checked: Vec<_> = (0..10)
            .map(|i| {
                checked(
                    &format!("t{i}"),
                    if i < 6 { "mine" } else { "other" },
                    "published",
                    "public",
                )
            })
            .collect();
        let (kept, dropped) = select(Some("a"), Some("mine"), &candidates, &checked, 20);
        let order: Vec<_> = kept.iter().map(|(c, _)| c.video_id.as_str()).collect();
        assert_eq!(order, ["t0", "t1", "t2", "t3", "t6", "t7", "t8", "t9"]);
        assert_eq!(dropped, [Dropped::ChannelCap, Dropped::ChannelCap]);
        let (kept, _) = select(Some("a"), Some("mine"), &candidates, &checked, 3);
        assert_eq!(kept.len(), 3);
    }

    /// Whatever the check returns, the answer is a subset of it with nothing non-public in it.
    #[test]
    fn select_output_is_always_a_public_subset_of_the_check() {
        let statuses = [
            "published",
            "draft",
            "processing",
            "failed",
            "deleted",
            "",
            "Published",
        ];
        let visibilities = ["public", "private", "unlisted", "", "PUBLIC"];
        let candidates = merge(None, &ids("c", 4), &ids("t", 20), &ids("r", 20));
        let mut checked = Vec::new();
        for (i, c) in candidates.iter().enumerate() {
            if i % 7 == 3 {
                continue;
            }
            checked.push(checked_entry(
                &c.video_id,
                statuses[i % statuses.len()],
                visibilities[i % visibilities.len()],
            ));
        }
        let (kept, _) = select(None, None, &candidates, &checked, 20);
        for (c, i) in &kept {
            let v = &checked[*i];
            assert_eq!(v.video_id, c.video_id);
            assert_eq!(
                (v.status.as_str(), v.visibility.as_str()),
                ("published", "public")
            );
        }
    }

    fn checked_entry(id: &str, status: &str, visibility: &str) -> Checked {
        checked(id, "ch", status, visibility)
    }
}
