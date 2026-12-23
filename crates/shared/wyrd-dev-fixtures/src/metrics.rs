//! Prometheus exposition and benchmark-snapshot metrics reader shared by
//! ordinary gateway tests and capacity benchmarks.

use std::collections::BTreeMap;

/// A production Prometheus histogram, used by metrics contract tests.
/// Benchmark latency distributions live in `wyrd-benchmark`.
#[derive(Debug, Default, Clone)]
pub struct Histogram {
    /// Cumulative `le` buckets.
    pub buckets: Vec<(f64, f64)>,
    /// Observed seconds.
    pub sum: f64,
    /// Observations.
    pub count: f64,
}

impl Histogram {
    /// The histogram of every `family` series whose labels contain each of
    /// `labels` in one scrape, summed across those series.
    #[must_use]
    pub fn read(metrics: &Metrics, family: &str, labels: &[&str]) -> Self {
        Self {
            buckets: metrics.buckets(family, labels),
            sum: metrics.sum(&format!("{family}_sum"), labels),
            count: metrics.sum(&format!("{family}_count"), labels),
        }
    }

    /// The observations `after` added to `self`; a bucket bound or series
    /// absent from `self` counts from zero.
    #[must_use]
    pub fn since(&self, after: &Self) -> Self {
        Self {
            buckets: deltas(&self.buckets, &after.buckets),
            sum: after.sum - self.sum,
            count: after.count - self.count,
        }
    }

    /// Exact mean, seconds, from `_sum` / `_count`, or `None` without
    /// observations.
    #[must_use]
    pub fn mean(&self) -> Option<f64> {
        (self.count > 0.0).then(|| self.sum / self.count)
    }
}

/// Every series of one read and its value: a production `/metrics`
/// exposition, or a benchmark snapshot's standard metrics.
pub struct Metrics(BTreeMap<String, f64>);

impl Metrics {
    /// The standard metrics of a benchmark `snapshot` as series: each
    /// counter's total, each gauge's value, and each histogram's
    /// observation count as `<family>_count`, labelled as Prometheus names
    /// them. Histogram distributions are read from the snapshot itself. A
    /// family the server never emitted is absent and sums to zero.
    ///
    /// # Errors
    ///
    /// Returns why the snapshot is incomplete evidence: its bounds dropped
    /// an observation, so a series may be absent, or a series refused an
    /// update, so its value may be stale. Either would read as a settled
    /// zero.
    #[cfg(feature = "bench")]
    pub fn of_snapshot(
        snapshot: &wyrd_benchmark::BenchmarkSnapshot,
    ) -> std::result::Result<Self, String> {
        if snapshot.dropped > 0 {
            return Err(format!(
                "the server's series bounds dropped {} observations, so its metrics are incomplete",
                snapshot.dropped
            ));
        }
        if let Some(refused) = snapshot.metrics.iter().find(|metric| metric.rejected > 0) {
            return Err(format!(
                "metric `{}` refused {} updates, so its value is stale",
                refused.name, refused.rejected
            ));
        }
        Ok(Self(
            snapshot
                .metrics
                .iter()
                .map(|metric| {
                    let (suffix, value) = match &metric.value {
                        wyrd_benchmark::MetricValue::Counter { total } => ("", *total as f64),
                        wyrd_benchmark::MetricValue::Gauge { value, .. } => ("", *value),
                        wyrd_benchmark::MetricValue::Histogram { count, .. } => {
                            ("_count", *count as f64)
                        }
                    };
                    let labels: Vec<String> = metric
                        .labels
                        .iter()
                        .map(|(label, value)| format!("{label}=\"{value}\""))
                        .collect();
                    let series = if labels.is_empty() {
                        format!("{}{suffix}", metric.name)
                    } else {
                        format!("{}{suffix}{{{}}}", metric.name, labels.join(","))
                    };
                    (series, value)
                })
                .collect(),
        ))
    }

    /// Parses a Prometheus text exposition, skipping comments: a production
    /// server's `/metrics` in its metrics contract tests, or literal text in
    /// tests of scrape consumers. A benchmark reads `Self::of_snapshot`.
    pub fn parse(exposition: &str) -> Self {
        Self(
            exposition
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| {
                    let (series, value) = line.rsplit_once(' ')?;
                    Some((series.to_owned(), value.parse().ok()?))
                })
                .collect(),
        )
    }

    /// The value of one `series`, named and labelled as Prometheus renders
    /// it, or `None` when the server never emitted it, so an unread counter
    /// never reads as zero.
    #[must_use]
    pub fn value(&self, series: &str) -> Option<f64> {
        self.0.get(series).copied()
    }

    /// Sums every series of `family` whose labels contain each of `labels`;
    /// an absent family reads as zero.
    pub fn sum(&self, family: &str, labels: &[&str]) -> f64 {
        self.0
            .iter()
            .filter(|(series, _)| {
                series.strip_prefix(family).is_some_and(|rest| {
                    (rest.is_empty() || rest.starts_with('{'))
                        && labels.iter().all(|label| rest.contains(label))
                })
            })
            .map(|(_, value)| value)
            .sum()
    }

    /// Every series of `family`, summed by the value of its `label`, so one
    /// scrape lists a labeled counter family without naming its members.
    pub fn by_label(&self, family: &str, label: &str) -> BTreeMap<String, f64> {
        let prefix = format!("{family}{{");
        let key = format!("{label}=\"");
        let mut values = BTreeMap::new();
        for (series, value) in &self.0 {
            let Some(value_of) = series
                .strip_prefix(&prefix)
                .and_then(|rest| rest.split(&key).nth(1))
                .and_then(|tail| tail.split('"').next())
            else {
                continue;
            };
            *values.entry(value_of.to_owned()).or_default() += value;
        }
        values
    }

    /// The cumulative `le` buckets of histogram `family`, summed across every
    /// series whose labels contain each of `labels`, in ascending bound
    /// order; `+Inf` reads as infinity.
    pub fn buckets(&self, family: &str, labels: &[&str]) -> Vec<(f64, f64)> {
        let mut buckets: BTreeMap<u64, (f64, f64)> = BTreeMap::new();
        let prefix = format!("{family}_bucket{{");
        for (series, value) in &self.0 {
            let Some(rest) = series.strip_prefix(&prefix) else {
                continue;
            };
            if !labels.iter().all(|label| rest.contains(label)) {
                continue;
            }
            let Some(bound) = rest
                .split("le=\"")
                .nth(1)
                .and_then(|tail| tail.split('"').next())
                .and_then(|bound| match bound {
                    "+Inf" => Some(f64::INFINITY),
                    finite => finite.parse::<f64>().ok(),
                })
            else {
                continue;
            };
            buckets.entry(bound.to_bits()).or_insert((bound, 0.0)).1 += value;
        }
        let mut sorted: Vec<(f64, f64)> = buckets.into_values().collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        sorted
    }
}

/// Bucket-by-bucket differences `after - before`, matching each bound by its
/// bit pattern.
fn deltas(before: &[(f64, f64)], after: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let before: BTreeMap<u64, f64> = before
        .iter()
        .map(|&(bound, count)| (bound.to_bits(), count))
        .collect();
    after
        .iter()
        .map(|&(bound, count)| {
            let prior = before.get(&bound.to_bits()).copied().unwrap_or(0.0);
            (bound, count - prior)
        })
        .collect()
}
