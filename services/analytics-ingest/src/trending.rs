//! The nightly trending job (docs/DESIGN.md §10.20): rank the last 7 days' views in the lake with one
//! Athena query and write this Region's item in the `trending` table.
//!
//! A video's score is its views, each weighted by half for every 2 days of age, so a video watched
//! a lot today outranks one watched a lot last week. Videos with fewer than 5 views, and any video
//! deleted in the last 30 days, are left out. The item holds ids and scores only: a reader must
//! still check each video's visibility, because views are recorded for unlisted and private
//! videos too.
//!
//! Exit codes: 0 done (or nothing to write), 1 failed in a way a retry may fix, 2 failed in a way
//! it can't (bad SQL, the workgroup's scan cap, access denied), which the CronJob doesn't retry.

use std::collections::HashMap;
use std::time::Duration;

use aws_sdk_athena::error::ProvideErrorMetadata;
use aws_sdk_athena::types::{QueryExecutionContext, QueryExecutionState, ResultSet};
use aws_sdk_dynamodb::types::AttributeValue;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};

pub const TABLE: &str = "trending";
pub const TOP: usize = 50;
pub const MIN_VIEWS: u64 = 5;
const HALF_LIFE_HOURS: f64 = 48.0;
const WINDOW_DAYS: i64 = 7;
const DELETES_DAYS: i64 = 30;
const QUERY_TIMEOUT: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub video_id: String,
    pub views: u64,
    pub score: f64,
}

#[derive(Debug)]
pub enum Failure {
    /// Retrying may help (throttling, a network error, an Athena internal error).
    Transient(String),
    /// Retrying can't help.
    Permanent(String),
}

impl Failure {
    pub fn exit_code(&self) -> i32 {
        match self {
            Failure::Transient(_) => 1,
            Failure::Permanent(_) => 2,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Transient(m) | Failure::Permanent(m) => f.write_str(m),
        }
    }
}

/// The query for a run at `now`. `dt` is the day Firehose received an object (UTC), never earlier
/// than the events in it, so reading from a day before the window's start covers everything.
/// Dates are literals: partition projection prunes on them.
pub fn query(database: &str, now: DateTime<Utc>) -> Result<String, Failure> {
    if database.is_empty()
        || !database
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(Failure::Permanent(format!(
            "bad database name {database:?}"
        )));
    }
    let hour = now
        .duration_trunc(TimeDelta::hours(1))
        .map_err(|e| Failure::Permanent(e.to_string()))?;
    let from_dt = (now - TimeDelta::days(DELETES_DAYS + 1)).format("%Y-%m-%d");
    let to_dt = now.format("%Y-%m-%d");
    let window_start = (hour - TimeDelta::days(WINDOW_DAYS)).format("%Y-%m-%d %H:%M:%S");
    let at = now.format("%Y-%m-%d %H:%M:%S");
    Ok(format!(
        r#"WITH ev AS (
  SELECT DISTINCT id, event_type, video_id, event_hour
  FROM "{database}"."events"
  WHERE dt BETWEEN '{from_dt}' AND '{to_dt}'
    AND event_type IN ('video.viewed', 'video.deleted')
    AND video_id IS NOT NULL
),
deleted AS (
  SELECT DISTINCT video_id FROM ev WHERE event_type = 'video.deleted'
),
views AS (
  SELECT video_id,
         count(*) AS views,
         sum(power(0.5, date_diff('hour', event_hour, TIMESTAMP '{at}') / {HALF_LIFE_HOURS:.1})) AS score
  FROM ev
  WHERE event_type = 'video.viewed' AND event_hour >= TIMESTAMP '{window_start}'
  GROUP BY video_id
)
SELECT v.video_id, v.views, v.score
FROM views v LEFT JOIN deleted d ON v.video_id = d.video_id
WHERE d.video_id IS NULL AND v.views >= {MIN_VIEWS}
ORDER BY v.score DESC, v.video_id
LIMIT {TOP}"#
    ))
}

/// The rows of one page of results. The first page starts with the column names, which is
/// skipped when it matches them.
pub fn parse(page: &ResultSet, first_page: bool) -> Result<Vec<Entry>, Failure> {
    let rows = page.rows();
    let skip = usize::from(
        first_page
            && rows.first().is_some_and(|r| {
                r.data()
                    .iter()
                    .map(|d| d.var_char_value().unwrap_or_default())
                    .eq(["video_id", "views", "score"])
            }),
    );
    rows[skip..]
        .iter()
        .map(|row| {
            let cell = |i: usize| {
                row.data()
                    .get(i)
                    .and_then(|d| d.var_char_value())
                    .ok_or_else(|| Failure::Permanent(format!("result row is missing column {i}")))
            };
            Ok(Entry {
                video_id: cell(0)?.to_string(),
                views: cell(1)?
                    .parse()
                    .map_err(|e| Failure::Permanent(format!("views: {e}")))?,
                score: cell(2)?
                    .parse()
                    .map_err(|e| Failure::Permanent(format!("score: {e}")))?,
            })
        })
        .collect()
}

/// The item for this Region.
pub fn item(
    region: &str,
    now: DateTime<Utc>,
    entries: &[Entry],
) -> HashMap<String, AttributeValue> {
    let videos = entries
        .iter()
        .map(|e| {
            AttributeValue::M(HashMap::from([
                (
                    "video_id".to_string(),
                    AttributeValue::S(e.video_id.clone()),
                ),
                ("views".to_string(), AttributeValue::N(e.views.to_string())),
                (
                    "score".to_string(),
                    AttributeValue::N(format!("{:.4}", e.score)),
                ),
            ]))
        })
        .collect();
    HashMap::from([
        ("region".to_string(), AttributeValue::S(region.to_string())),
        (
            "as_of".to_string(),
            AttributeValue::S(now.format("%Y-%m-%d").to_string()),
        ),
        (
            "computed_at".to_string(),
            AttributeValue::S(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        ),
        ("videos".to_string(), AttributeValue::L(videos)),
    ])
}

/// Write the item unless a newer day's result is already there. A same-day rerun replaces it.
/// Returns false when a newer item won.
pub async fn write(
    db: &aws_sdk_dynamodb::Client,
    table: &str,
    item: HashMap<String, AttributeValue>,
) -> Result<bool, Failure> {
    let as_of = item["as_of"].clone();
    let result = db
        .put_item()
        .table_name(table)
        .set_item(Some(item))
        .condition_expression("attribute_not_exists(#region) OR as_of <= :as_of")
        .expression_attribute_names("#region", "region")
        .expression_attribute_values(":as_of", as_of)
        .send()
        .await;
    match result {
        Ok(_) => Ok(true),
        Err(e) => {
            let service = e.as_service_error();
            if service.is_some_and(|s| s.is_conditional_check_failed_exception()) {
                return Ok(false);
            }
            let text = aws_sdk_dynamodb::error::DisplayErrorContext(&e).to_string();
            if text.contains("AccessDenied")
                || service.is_some_and(|s| s.is_resource_not_found_exception())
            {
                Err(Failure::Permanent(text))
            } else {
                Err(Failure::Transient(text))
            }
        }
    }
}

fn athena_failure<E>(e: aws_sdk_athena::error::SdkError<E>) -> Failure
where
    E: std::error::Error + ProvideErrorMetadata + 'static,
{
    let code = e.code().unwrap_or_default().to_string();
    let text = aws_sdk_athena::error::DisplayErrorContext(&e).to_string();
    if code.contains("AccessDenied") || code == "InvalidRequestException" {
        Failure::Permanent(text)
    } else {
        Failure::Transient(text)
    }
}

/// Run the query in the workgroup and return the ranked videos.
pub async fn run_query(
    athena: &aws_sdk_athena::Client,
    workgroup: &str,
    database: &str,
    sql: String,
) -> Result<Vec<Entry>, Failure> {
    let started = athena
        .start_query_execution()
        .query_string(sql)
        .work_group(workgroup)
        .query_execution_context(QueryExecutionContext::builder().database(database).build())
        .send()
        .await
        .map_err(athena_failure)?;
    let id = started
        .query_execution_id()
        .ok_or_else(|| Failure::Transient("Athena returned no query id".into()))?
        .to_string();

    let begun = std::time::Instant::now();
    let mut wait = Duration::from_millis(500);
    loop {
        let out = athena
            .get_query_execution()
            .query_execution_id(&id)
            .send()
            .await
            .map_err(athena_failure)?;
        let exec = out
            .query_execution()
            .ok_or_else(|| Failure::Transient("no query execution".into()))?;
        let status = exec.status();
        match status.and_then(|s| s.state()) {
            Some(QueryExecutionState::Succeeded) => {
                let scanned = exec.statistics().and_then(|s| s.data_scanned_in_bytes());
                tracing::info!(query_id = %id, data_scanned_in_bytes = scanned, "query succeeded");
                break;
            }
            Some(QueryExecutionState::Failed) | Some(QueryExecutionState::Cancelled) => {
                let reason = status
                    .and_then(|s| s.state_change_reason())
                    .unwrap_or_default()
                    .to_string();
                // Error category 2 is a user error (bad SQL, the scan cap); see Athena's
                // AthenaError type.
                let user = status
                    .and_then(|s| s.athena_error())
                    .and_then(|e| e.error_category())
                    == Some(2);
                let msg = format!("query {id} failed: {reason}");
                return Err(if user {
                    Failure::Permanent(msg)
                } else {
                    Failure::Transient(msg)
                });
            }
            _ => {}
        }
        if begun.elapsed() > QUERY_TIMEOUT {
            let _ = athena
                .stop_query_execution()
                .query_execution_id(&id)
                .send()
                .await;
            return Err(Failure::Transient(format!(
                "query {id} ran over {QUERY_TIMEOUT:?}"
            )));
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(5));
    }

    let mut entries = Vec::new();
    let mut token: Option<String> = None;
    let mut first = true;
    loop {
        let page = athena
            .get_query_results()
            .query_execution_id(&id)
            .set_next_token(token.take())
            .send()
            .await
            .map_err(athena_failure)?;
        if let Some(rs) = page.result_set() {
            entries.extend(parse(rs, first)?);
        }
        first = false;
        match page.next_token() {
            Some(t) => token = Some(t.to_string()),
            None => break,
        }
    }
    Ok(entries)
}

/// The whole job. Reads `ATHENA_WORKGROUP`, `ANALYTICS_DATABASE`, `TABLE_PREFIX` and the Region.
pub async fn run() -> Result<(), Failure> {
    let env =
        |k: &str| std::env::var(k).map_err(|_| Failure::Permanent(format!("{k} must be set")));
    let workgroup = env("ATHENA_WORKGROUP")?;
    let database = env("ANALYTICS_DATABASE")?;
    let region = std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .map_err(|_| Failure::Permanent("AWS_REGION must be set".into()))?;
    let now = Utc::now();
    let sql = query(&database, now)?;

    let shared = shared::aws::base_config().await;
    let athena = aws_sdk_athena::Client::new(&shared);
    let entries = run_query(&athena, &workgroup, &database, sql).await?;
    if entries.is_empty() {
        tracing::info!("no video has enough views; leaving the current item");
        return Ok(());
    }

    let config = shared::config::ServiceConfig::from_env("trending");
    let db = shared::dynamo::create_client(&config).await;
    let table = shared::tables::table(TABLE);
    if write(&db, &table, item(&region, now, &entries)).await? {
        tracing::info!(videos = entries.len(), table, "trending written");
    } else {
        tracing::info!(table, "a newer result is already there; left it");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_athena::types::{Datum, Row};
    use chrono::TimeZone;

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 1, 30, 12).unwrap()
    }

    #[test]
    fn query_reads_the_right_days_and_includes_the_current_hour() {
        let q = query("rewind_dev_analytics", at()).unwrap();
        assert!(q.contains(r#"FROM "rewind_dev_analytics"."events""#));
        // 31 days of objects for the delete filter, through today.
        assert!(q.contains("dt BETWEEN '2026-11-09' AND '2026-12-10'"));
        // Views from 7 days before the current hour, so the current hour counts.
        assert!(q.contains("event_hour >= TIMESTAMP '2026-12-03 01:00:00'"));
        assert!(q.contains("TIMESTAMP '2026-12-10 01:30:12'"));
        assert!(q.contains("v.views >= 5"));
        assert!(q.contains("LIMIT 50"));
        assert!(q.contains("SELECT DISTINCT id"));
    }

    #[test]
    fn query_refuses_odd_database_names() {
        for bad in ["", "a-b", "x\"; DROP", "Upper"] {
            assert!(matches!(query(bad, at()), Err(Failure::Permanent(_))));
        }
    }

    fn row(cells: &[&str]) -> Row {
        Row::builder()
            .set_data(Some(
                cells
                    .iter()
                    .map(|c| Datum::builder().var_char_value(*c).build())
                    .collect(),
            ))
            .build()
    }

    #[test]
    fn parse_skips_the_header_row_once() {
        let rs = ResultSet::builder()
            .rows(row(&["video_id", "views", "score"]))
            .rows(row(&["v1", "12", "7.25"]))
            .rows(row(&["v2", "5", "3.5"]))
            .build();
        let got = parse(&rs, true).unwrap();
        assert_eq!(
            got,
            vec![
                Entry {
                    video_id: "v1".into(),
                    views: 12,
                    score: 7.25
                },
                Entry {
                    video_id: "v2".into(),
                    views: 5,
                    score: 3.5
                },
            ]
        );
        let later = ResultSet::builder().rows(row(&["v3", "6", "1.0"])).build();
        assert_eq!(parse(&later, false).unwrap().len(), 1);
    }

    #[test]
    fn parse_rejects_bad_rows() {
        let rs = ResultSet::builder().rows(row(&["v1", "many", "1"])).build();
        assert!(parse(&rs, false).is_err());
        let short = ResultSet::builder().rows(row(&["v1"])).build();
        assert!(parse(&short, false).is_err());
    }

    #[test]
    fn item_layout() {
        let i = item(
            "us-west-2",
            at(),
            &[Entry {
                video_id: "v1".into(),
                views: 9,
                score: 4.123456,
            }],
        );
        assert_eq!(i["region"], AttributeValue::S("us-west-2".into()));
        assert_eq!(i["as_of"], AttributeValue::S("2026-12-10".into()));
        let AttributeValue::L(videos) = &i["videos"] else {
            panic!()
        };
        let AttributeValue::M(v) = &videos[0] else {
            panic!()
        };
        assert_eq!(v["score"], AttributeValue::N("4.1235".into()));
        assert_eq!(v["views"], AttributeValue::N("9".into()));
    }
}
