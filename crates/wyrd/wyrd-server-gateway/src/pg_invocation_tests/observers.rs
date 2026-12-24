//! Metric and trace sinks the gateway observability proofs read back.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

/// Recorder keeping every registered metric series and each gauge's value.
#[derive(Default)]
pub(super) struct SeriesRecorder {
    /// Every registered series rendered as `name{label=value,...}`.
    pub(super) series: Mutex<BTreeSet<String>>,
    /// Gauge values by rendered series.
    gauges: Mutex<HashMap<String, Arc<metrics::atomics::AtomicU64>>>,
}

impl SeriesRecorder {
    /// Records `key` and returns its rendered series.
    fn register(&self, key: &metrics::Key) -> String {
        let mut labels = key
            .labels()
            .map(|label| format!("{}={}", label.key(), label.value()))
            .collect::<Vec<_>>();
        labels.sort();
        let rendered = format!("{}{{{}}}", key.name(), labels.join(","));
        self.series.lock().expect("series").insert(rendered.clone());
        rendered
    }

    /// Current value of the gauge `series`, or zero when never registered.
    pub(super) fn gauge(&self, series: &str) -> f64 {
        self.gauges
            .lock()
            .expect("gauges")
            .get(series)
            .map_or(0.0, |value| {
                f64::from_bits(value.load(std::sync::atomic::Ordering::Relaxed))
            })
    }
}

impl metrics::Recorder for SeriesRecorder {
    /// Ignores descriptions.
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores descriptions.
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores descriptions.
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Records the series of a counter.
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        self.register(key);
        metrics::Counter::noop()
    }
    /// Records the series of a gauge and tracks its value.
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        let series = self.register(key);
        metrics::Gauge::from_arc(Arc::clone(
            self.gauges
                .lock()
                .expect("gauges")
                .entry(series)
                .or_default(),
        ))
    }
    /// Records the series of a histogram.
    fn register_histogram(
        &self,
        key: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        self.register(key);
        metrics::Histogram::noop()
    }
}

/// Shared buffer receiving formatted trace output.
#[derive(Clone, Default)]
pub(super) struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl TraceBuffer {
    /// Everything written so far.
    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("trace buffer")).into_owned()
    }
}

impl std::io::Write for TraceBuffer {
    /// Appends formatted trace output.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("trace buffer")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Nothing is buffered outside the shared vector.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TraceBuffer {
    type Writer = Self;

    /// Hands out a handle to the shared buffer.
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
