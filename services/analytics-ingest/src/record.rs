//! What analytics-ingest stores for one event: a flat record built field by field, never the raw
//! event (docs/DESIGN.md §10.20). The lake keeps ids only, with the event time cut to the hour, so
//! a row can't be lined up with a user's view history or a comment's author. Records that Firehose
//! can't convert land raw in the bucket's errors/ prefix, so the allowlist has to hold here, before
//! anything is sent.
//!
//! The columns are listed once, in `infra/modules/analytics/schema.json`, which Terraform turns
//! into the Glue table; the tests below check this record has exactly those keys.

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde::Serialize;
use shared::events::{Event, VIDEO_DELETED, VIDEO_VIEWED};

/// The queue analytics-ingest consumes.
pub const QUEUE: &str = "analytics-ingest.events";

/// The hourly canary ping: the lake's heartbeat.
pub const CANARY_PING: &str = "canary.ping";
/// Published only by `scripts/rabbitmq-drill.sh lake`.
pub const DRILL_LAKE: &str = "drill.lake";

/// The event types bound to [`QUEUE`] (helm/messaging/values.yaml). Every one must have an id
/// shape that carries nothing but random or video ids; [`LakeRecord::from_event`] checks it.
pub const BOUND_TYPES: [&str; 4] = [VIDEO_VIEWED, VIDEO_DELETED, CANARY_PING, DRILL_LAKE];

/// One row of the lake's `events` table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LakeRecord {
    /// The CloudEvents id, for deduplication (Firehose delivers at least once).
    pub id: String,
    pub event_type: String,
    /// Absent for the canary ping and drill events.
    pub video_id: Option<String>,
    pub region: String,
    /// The event time cut to the hour, in epoch milliseconds (the Glue column is a timestamp).
    pub event_hour: i64,
}

impl LakeRecord {
    /// Build the record, or say why the event can't go into the lake (it is then dead-lettered).
    pub fn from_event(event: &Event) -> Result<Self, String> {
        let event_type = event.event_type.as_str();
        if !BOUND_TYPES.contains(&event_type) {
            return Err(format!("event type {event_type} isn't stored in the lake"));
        }
        if !id_has_expected_shape(event_type, &event.id) {
            return Err(format!(
                "a {event_type} id doesn't have the expected shape, so it may carry other data"
            ));
        }
        if event.region.is_empty() {
            return Err("event has no region".into());
        }
        let time = DateTime::parse_from_rfc3339(&event.time)
            .map_err(|e| format!("event time doesn't parse: {e}"))?
            .with_timezone(&Utc);
        let hour = time
            .duration_trunc(TimeDelta::hours(1))
            .map_err(|e| format!("event time out of range: {e}"))?;
        let video_id = match event_type {
            VIDEO_VIEWED | VIDEO_DELETED => {
                let id = event.video_id().unwrap_or_default();
                if uuid::Uuid::parse_str(id).is_err() {
                    return Err(format!("{event_type} has no valid video_id"));
                }
                Some(id.to_string())
            }
            _ => None,
        };
        Ok(Self {
            id: event.id.clone(),
            event_type: event_type.to_string(),
            video_id,
            region: event.region.clone(),
            event_hour: hour.timestamp_millis(),
        })
    }

    /// One newline-terminated JSON line, the form Firehose's JSON deserializer reads.
    pub fn to_line(&self) -> Vec<u8> {
        let mut line = serde_json::to_vec(self).expect("serializing a LakeRecord");
        line.push(b'\n');
        line
    }
}

/// The id each bound type is published with. `video.viewed` uses a random UUID (social),
/// `video.deleted` is `video.deleted:<video_id>` (catalog), `canary.ping` is
/// `canary.ping:<uuid>` (canary) and the drill uses `drill-<run>-<n>`. An id in another shape
/// (`comment.created:<comment_id>`, `video.published:<id>:<millis>`) could carry a comment id or an
/// exact time, so it is refused.
fn id_has_expected_shape(event_type: &str, id: &str) -> bool {
    let is_uuid = |s: &str| uuid::Uuid::parse_str(s).is_ok();
    match event_type {
        VIDEO_VIEWED => is_uuid(id),
        VIDEO_DELETED => id.strip_prefix("video.deleted:").is_some_and(is_uuid),
        CANARY_PING => id.strip_prefix("canary.ping:").is_some_and(is_uuid),
        DRILL_LAKE => id.strip_prefix("drill-").is_some_and(|rest| {
            rest.split_once('-').is_some_and(|(run, n)| {
                !run.is_empty()
                    && run.chars().all(|c| c.is_ascii_hexdigit())
                    && !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_digit())
            })
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VIDEO: &str = "6f2c9a52-7d0e-4c8a-9f43-2b7d8e1a5c10";

    fn event(event_type: &str, id: &str, data: serde_json::Value) -> Event {
        let mut e = Event::new("/test", "us-west-2", event_type, id.to_string(), data);
        e.time = "2026-12-09T18:42:17.123Z".to_string();
        e
    }

    fn columns() -> Vec<String> {
        // The image build copies only services/, so this file is read in tests only.
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../infra/modules/analytics/schema.json"))
                .unwrap();
        schema["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn record_has_exactly_the_glue_columns() {
        let r = LakeRecord::from_event(&event(
            VIDEO_VIEWED,
            &uuid::Uuid::new_v4().to_string(),
            json!({ "video_id": VIDEO }),
        ))
        .unwrap();
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        let keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        let mut want = columns();
        want.sort();
        let mut got = keys.clone();
        got.sort();
        assert_eq!(got, want);
        for k in keys {
            for bad in [
                "user", "ip", "agent", "email", "name", "comment", "text", "channel",
            ] {
                assert!(!k.contains(bad), "column {k} looks like personal data");
            }
        }
    }

    #[test]
    fn view_keeps_ids_and_the_hour_only() {
        let id = uuid::Uuid::new_v4().to_string();
        let r = LakeRecord::from_event(&event(
            VIDEO_VIEWED,
            &id,
            json!({ "video_id": VIDEO, "user_id": "u-1", "extra": "x" }),
        ))
        .unwrap();
        assert_eq!(r.id, id);
        assert_eq!(r.video_id.as_deref(), Some(VIDEO));
        assert_eq!(r.region, "us-west-2");
        // 2026-12-09T18:00:00Z
        assert_eq!(r.event_hour, 1796839200000);
        let line = String::from_utf8(r.to_line()).unwrap();
        assert!(line.ends_with('\n'));
        assert!(!line.contains("u-1") && !line.contains("extra"));
    }

    #[test]
    fn canary_and_drill_have_no_video() {
        let ping = LakeRecord::from_event(&event(
            CANARY_PING,
            &format!("canary.ping:{}", uuid::Uuid::new_v4()),
            json!({}),
        ))
        .unwrap();
        assert_eq!(ping.video_id, None);
        let drill =
            LakeRecord::from_event(&event(DRILL_LAKE, "drill-0a1b2c-42", json!({}))).unwrap();
        assert_eq!(drill.event_type, DRILL_LAKE);
    }

    #[test]
    fn ids_that_could_carry_other_data_are_refused() {
        let comment = uuid::Uuid::new_v4();
        for (t, id) in [
            (VIDEO_VIEWED, format!("comment.created:{comment}")),
            (
                VIDEO_DELETED,
                format!("video.deleted:{VIDEO}:1796839200000"),
            ),
            (VIDEO_DELETED, VIDEO.to_string()),
            (CANARY_PING, "canary.ping:someone@example.com".to_string()),
            (DRILL_LAKE, "drill-run-1".to_string()),
        ] {
            let e = event(t, &id, json!({ "video_id": VIDEO }));
            assert!(LakeRecord::from_event(&e).is_err(), "{t} {id} was accepted");
        }
    }

    #[test]
    fn unbound_types_and_bad_events_are_refused() {
        let id = uuid::Uuid::new_v4().to_string();
        for t in ["comment.created", "video.published", "drill.poison"] {
            assert!(LakeRecord::from_event(&event(t, &id, json!({ "video_id": VIDEO }))).is_err());
        }
        let no_video = event(VIDEO_VIEWED, &id, json!({}));
        assert!(LakeRecord::from_event(&no_video).is_err());
        let mut bad_time = event(VIDEO_VIEWED, &id, json!({ "video_id": VIDEO }));
        bad_time.time = "yesterday".into();
        assert!(LakeRecord::from_event(&bad_time).is_err());
    }

    #[test]
    fn bound_types_match_the_queue_bindings() {
        // helm/messaging/values.yaml declares the queue's bindings; they must be exactly the types
        // this module checks ids for.
        let values = include_str!("../../../helm/messaging/values.yaml");
        let after = values
            .split_once(&format!("  {QUEUE}:"))
            .expect("queue in values.yaml")
            .1;
        let line = after
            .lines()
            .find(|l| l.trim_start().starts_with("bindings:"))
            .unwrap();
        let list = line.split_once('[').unwrap().1.split_once(']').unwrap().0;
        let mut bound: Vec<&str> = list.split(',').map(str::trim).collect();
        bound.sort();
        let mut want = BOUND_TYPES.to_vec();
        want.sort();
        assert_eq!(bound, want);
    }
}
