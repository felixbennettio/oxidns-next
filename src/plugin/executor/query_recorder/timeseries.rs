//! Calendar-aligned, exact time-series aggregation shared by every SQL backend.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

use super::model::{TimeseriesBucket, TimeseriesPoint, TimeseriesQuery, TimeseriesResponse};
use crate::infra::error::{DnsError, Result};

pub(super) const SAMPLE_LIMIT: usize = 10_000;

pub(super) struct Sample {
    pub(super) created_at_ms: i64,
    pub(super) elapsed_ms: u64,
    pub(super) error: bool,
    pub(super) has_response: bool,
    pub(super) servfail: bool,
}

pub(super) fn finish_sampled(
    query: TimeseriesQuery,
    samples: Vec<Sample>,
    sample_truncated: bool,
) -> Result<TimeseriesResponse> {
    let sample_size = samples.len() as u64;
    let sample_since_ms = samples.last().map(|sample| sample.created_at_ms);
    let sample_until_ms = samples.first().map(|sample| sample.created_at_ms);
    let since_ms = if sample_truncated {
        sample_since_ms
    } else {
        query
            .since_ms
            .map(i64::try_from)
            .transpose()
            .map_err(|err| DnsError::runtime(err.to_string()))?
            .or(sample_since_ms)
    }
    .unwrap_or(0);
    let until_ms = query
        .until_ms
        .map(i64::try_from)
        .transpose()
        .map_err(|err| DnsError::runtime(err.to_string()))?
        .or(sample_until_ms)
        .unwrap_or(since_ms);
    let bucket_ms = query.bucket.millis(since_ms, until_ms, query.max_buckets);

    #[derive(Default)]
    struct Aggregator {
        total: u64,
        error_count: u64,
        no_response_count: u64,
        servfail_count: u64,
        elapsed_sum: u64,
        elapsed_values: Vec<u64>,
    }
    let mut buckets: std::collections::BTreeMap<i64, Aggregator> =
        std::collections::BTreeMap::new();
    for sample in samples {
        let bucket = bucket_floor(sample.created_at_ms, bucket_ms);
        let aggregator = buckets.entry(bucket).or_default();
        aggregator.total += 1;
        if sample.error {
            aggregator.error_count += 1;
        } else if !sample.has_response {
            aggregator.no_response_count += 1;
        } else if sample.servfail {
            aggregator.servfail_count += 1;
        }
        aggregator.elapsed_sum = aggregator.elapsed_sum.saturating_add(sample.elapsed_ms);
        aggregator.elapsed_values.push(sample.elapsed_ms);
    }

    let mut points: Vec<TimeseriesPoint> = Vec::with_capacity(buckets.len());
    for (bucket, mut aggregator) in buckets {
        let avg_ms = aggregator.elapsed_sum as f64 / aggregator.total as f64;
        let p95_ms = percentile_value(&mut aggregator.elapsed_values, 0.95);
        points.push(TimeseriesPoint {
            bucket_ms: bucket,
            total: aggregator.total,
            error_count: aggregator.error_count,
            no_response_count: aggregator.no_response_count,
            servfail_count: aggregator.servfail_count,
            partial: bucket < since_ms
                || bucket.saturating_add(bucket_ms).saturating_sub(1) > until_ms
                || (sample_truncated && bucket == bucket_floor(since_ms, bucket_ms)),
            avg_ms,
            p95_ms,
        });
    }
    if points.len() > query.max_buckets {
        let drop = points.len() - query.max_buckets;
        points.drain(0..drop);
    }

    Ok(TimeseriesResponse {
        ok: true,
        sample_size,
        sample_limit: SAMPLE_LIMIT,
        sample_truncated,
        sample_since_ms,
        sample_until_ms,
        bucket_ms,
        since_ms: since_ms.max(0) as u64,
        until_ms: until_ms.max(0) as u64,
        points,
    })
}

fn bucket_floor(created_at_ms: i64, bucket_ms: i64) -> i64 {
    if bucket_ms <= 0 {
        return created_at_ms;
    }
    let remainder = created_at_ms.rem_euclid(bucket_ms);
    created_at_ms - remainder
}

fn percentile_value(values: &mut [u64], quantile: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    super::store::percentile_of_sorted(values, quantile)
}

impl TimeseriesBucket {
    pub(super) fn key(self, millis: i64, width: i64) -> Result<i64> {
        if self != Self::Month {
            return Ok(millis.div_euclid(width));
        }
        let date = Timestamp::from_millisecond(millis)
            .map_err(|e| DnsError::runtime(e.to_string()))?
            .to_zoned(TimeZone::UTC);
        Ok(i64::from(date.year()) * 12 + i64::from(date.month()) - 1)
    }

    pub(super) fn start(self, key: i64, width: i64) -> Result<i64> {
        if self != Self::Month {
            return key
                .checked_mul(width)
                .ok_or_else(|| DnsError::runtime("bucket overflow"));
        }
        let year =
            i16::try_from(key.div_euclid(12)).map_err(|e| DnsError::runtime(e.to_string()))?;
        let month = (key.rem_euclid(12) + 1) as i8;
        Date::new(year, month, 1)
            .and_then(|date| date.at(0, 0, 0, 0).to_zoned(TimeZone::UTC))
            .map(|date| date.timestamp().as_millisecond())
            .map_err(|e| DnsError::runtime(e.to_string()))
    }
}

pub(super) struct Window {
    pub(super) since: u64,
    pub(super) until: u64,
    pub(super) width: i64,
    first: i64,
    last: i64,
    bucket: TimeseriesBucket,
}

impl Window {
    pub(super) fn new(query: &TimeseriesQuery) -> Result<Self> {
        let until = query
            .until_ms
            .unwrap_or_else(|| Timestamp::now().as_millisecond().max(0) as u64);
        let end = i64::try_from(until).map_err(|e| DnsError::runtime(e.to_string()))?;
        if query.since_ms.is_some_and(|since| since > until) {
            return Err(DnsError::runtime("since_ms must not exceed until_ms"));
        }
        let since = i64::try_from(query.since_ms.unwrap_or(0))
            .map_err(|err| DnsError::runtime(err.to_string()))?;
        let width = query.bucket.millis(since, end, query.max_buckets);
        let last = query.bucket.key(end, width)?;
        let earliest = last - query.max_buckets.clamp(1, 720) as i64 + 1;
        let since = query
            .since_ms
            .unwrap_or(0)
            .max(query.bucket.start(earliest, width)?.max(0) as u64);
        let first = query.bucket.key(since as i64, width)?;
        Ok(Self {
            since,
            until,
            width,
            first,
            last,
            bucket: query.bucket,
        })
    }

    pub(super) fn start(&self, key: i64) -> Result<i64> {
        self.bucket.start(key, self.width)
    }

    pub(super) fn finish(self, rows: Vec<TimeseriesPoint>) -> Result<TimeseriesResponse> {
        let mut by_time: BTreeMap<_, _> =
            rows.into_iter().map(|row| (row.bucket_ms, row)).collect();
        let mut points = Vec::with_capacity((self.last - self.first + 1) as usize);
        for key in self.first..=self.last {
            let bucket_ms = self.start(key)?;
            let mut point = by_time.remove(&bucket_ms).unwrap_or(TimeseriesPoint {
                bucket_ms,
                total: 0,
                error_count: 0,
                no_response_count: 0,
                servfail_count: 0,
                partial: false,
                avg_ms: 0.0,
                p95_ms: 0,
            });
            point.partial = bucket_ms < self.since as i64
                || self.start(key + 1)?.saturating_sub(1) > self.until as i64;
            points.push(point);
        }
        Ok(TimeseriesResponse {
            ok: true,
            sample_size: points.iter().map(|point| point.total).sum(),
            sample_limit: 0,
            sample_truncated: false,
            sample_since_ms: None,
            sample_until_ms: None,
            bucket_ms: self.width,
            since_ms: self.since,
            until_ms: self.until,
            points,
        })
    }
}

/// Aggregate the entire selected range in SQL. The latency histogram preserves
/// exact nearest-rank P95 without loading one Rust value per DNS request.
pub(super) fn aggregation_sql(
    table: &str,
    filter: &str,
    bucket: &str,
    integer: &str,
    float: &str,
) -> String {
    format!(
        "WITH histogram AS (
            SELECT {bucket} AS bucket_key, r.elapsed_ms, COUNT(*) AS n,
                   SUM(CASE WHEN r.error IS NOT NULL THEN 1 ELSE 0 END) AS errors,
                   SUM(CASE WHEN r.error IS NULL AND r.has_response = 0 THEN 1 ELSE 0 END) AS missing,
                   SUM(CASE WHEN r.error IS NULL AND r.has_response != 0 AND r.rcode = 'Server Failure' THEN 1 ELSE 0 END) AS servfails
            FROM {table} r WHERE {filter}
            GROUP BY {bucket}, r.elapsed_ms
        ), ranked AS (
            SELECT *, SUM(n) OVER (PARTITION BY bucket_key) AS bucket_total,
                   SUM(n) OVER (PARTITION BY bucket_key ORDER BY elapsed_ms ROWS UNBOUNDED PRECEDING) AS cumulative
            FROM histogram
        )
        SELECT CAST(bucket_key AS {integer}), CAST(MAX(bucket_total) AS {integer}),
               CAST(SUM(errors) AS {integer}), CAST(SUM(missing) AS {integer}),
               CAST(SUM(1.0 * elapsed_ms * n) / MAX(bucket_total) AS {float}),
               CAST(MIN(CASE WHEN cumulative * 100 >= bucket_total * 95 THEN elapsed_ms END) AS {integer}),
               CAST(SUM(servfails) AS {integer})
        FROM ranked GROUP BY bucket_key ORDER BY bucket_key"
    )
}

#[cfg(test)]
mod tests {
    use super::super::model::QueryRecordFilter;
    use super::*;

    #[test]
    fn sqlite_aggregates_all_records_and_exact_weighted_p95() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE records(created_at_ms INTEGER, elapsed_ms INTEGER, error TEXT, has_response INTEGER, rcode TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 20000)
             INSERT INTO records SELECT CASE WHEN i <= 10000 THEN 1000 ELSE 86401000 END,
                 CASE WHEN i % 100 < 95 THEN 10 ELSE 1000 END, NULL, 1, NULL FROM n;
             INSERT INTO records VALUES (1000, 1000, 'failed', 0, NULL), (172801000, 20, NULL, 0, NULL);"
        ).unwrap();
        let sql = aggregation_sql(
            "records",
            "r.created_at_ms >= 0",
            "r.created_at_ms / 86400000",
            "INTEGER",
            "REAL",
        );
        let rows = conn
            .prepare(&sql)
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.iter().map(|row| row.1).sum::<i64>(), 20002);
        assert_eq!(
            (rows[0].1, rows[0].2, rows[0].3, rows[0].5),
            (10001, 1, 0, 1000)
        );
        assert_eq!((rows[1].1, rows[1].5), (10000, 10));
        assert!((rows[1].4 - 59.5).abs() < 0.0001);
        assert_eq!((rows[2].1, rows[2].3), (1, 1));
    }

    #[test]
    fn month_buckets_follow_leap_year_and_year_boundaries() {
        let bucket = TimeseriesBucket::Month;
        let january = bucket
            .key(
                "2024-01-31T23:59:59Z"
                    .parse::<Timestamp>()
                    .unwrap()
                    .as_millisecond(),
                0,
            )
            .unwrap();
        assert_eq!(
            bucket.start(january + 1, 0).unwrap(),
            "2024-02-01T00:00:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_millisecond()
        );
        assert_eq!(
            bucket.start(january + 2, 0).unwrap() - bucket.start(january + 1, 0).unwrap(),
            29 * 86_400_000
        );
        assert_eq!(
            bucket.start(january + 12, 0).unwrap(),
            "2025-01-01T00:00:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_millisecond()
        );
    }

    #[test]
    fn empty_year_has_twelve_calendar_buckets() {
        let until = "2024-12-15T12:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond() as u64;
        let response = Window::new(&TimeseriesQuery {
            since_ms: None,
            until_ms: Some(until),
            filter: QueryRecordFilter::default(),
            bucket: TimeseriesBucket::Month,
            max_buckets: 12,
        })
        .unwrap()
        .finish(vec![])
        .unwrap();
        assert_eq!(response.points.len(), 12);
        assert_eq!(response.sample_size, 0);
        assert!(
            response
                .points
                .windows(2)
                .all(|pair| pair[0].bucket_ms < pair[1].bucket_ms)
        );
    }
}
