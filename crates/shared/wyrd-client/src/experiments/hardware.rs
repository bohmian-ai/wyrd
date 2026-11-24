//! Portable hardware sampling of a Run's producing host and process.
//!
//! Adapted from the predecessor's sysinfo sampler: host CPU and per-core
//! utilization, host memory, and network bytes over the sample interval, plus
//! the producing process's resident memory and disk bytes over the interval.
//! A measurement the host cannot provide, or an interval measurement without
//! a usable baseline, is reported as a limitation, never as zero.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sysinfo::{
    MINIMUM_CPU_UPDATE_INTERVAL, Networks, Pid, ProcessRefreshKind, ProcessesToUpdate, System,
};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use wyrd_spec::experiment::{
    HardwareLimitation, HardwareMeasurement, HardwareRecording, HardwareScope,
};

use super::Writer;

/// How long after a handle opens its first sample is taken, so an
/// unfinished Run shows hardware early.
const FIRST_SAMPLE: Duration = Duration::from_secs(1);
/// Interval between later samples.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// Interval measurements that need a baseline, by name.
const CPU: [&str; 2] = ["cpu.cpu_percent_utilization", "cpu.cpu_percent_per_core"];
/// Host memory measurements, by name.
const MEMORY: [&str; 5] = [
    "memory.free_memory",
    "memory.total_memory",
    "memory.used_memory",
    "memory.available_memory",
    "memory.used_percent_memory",
];
/// Network interval measurements, by name.
const NETWORK: [&str; 2] = ["network.bytes_recv", "network.bytes_sent"];
/// Process disk interval measurements, by name.
const DISK: [&str; 2] = ["process.disk_read_bytes", "process.disk_written_bytes"];
/// Process resident memory, by name.
const RESIDENT: &str = "process.resident_memory";
/// Why a sample's measurements are missing when the queue refused them.
const QUEUE_FULL: &str = "the Run's local queue was full, so this sample was not recorded";

/// The hardware sampler of one recording handle: the counters it last read
/// and the Run's hardware state as this producer reports it.
pub(super) struct Sampler {
    /// Host CPU, memory and process readings.
    system: System,
    /// Host network interfaces.
    networks: Networks,
    /// The producing process, when the platform names it.
    pid: Option<Pid>,
    /// Host and process this producer samples, so measurements of another
    /// host or process resuming the Run never merge with these.
    producer: String,
    /// When the counters were last read.
    read_at: Instant,
    /// Received and sent byte totals per interface at the last read.
    interfaces: BTreeMap<String, (u64, u64)>,
    /// The process's read and written disk byte totals at the last read.
    disk: Option<(u64, u64)>,
    /// The Run's hardware state: enabled, with every limitation recorded.
    state: HardwareRecording,
}

impl Sampler {
    /// Read the baseline every interval measurement is taken against,
    /// keeping the limitations `recorded` already holds. Reads host counters,
    /// so callers run it off the async workers.
    pub(super) fn new(recorded: HardwareRecording) -> Self {
        let pid = sysinfo::get_current_pid().ok();
        let host = System::host_name().unwrap_or_else(|| "unknown-host".to_owned());
        let process = pid.map_or_else(|| "unknown-process".to_owned(), |pid| pid.to_string());
        let mut producer = format!("{host}/{process}");
        if producer.chars().count() > wyrd_spec::experiment::MAX_NAME_CHARS {
            producer = producer
                .chars()
                .take(wyrd_spec::experiment::MAX_NAME_CHARS)
                .collect();
        }
        let mut sampler = Self {
            system: System::new(),
            networks: Networks::new_with_refreshed_list(),
            pid,
            producer,
            read_at: Instant::now(),
            interfaces: BTreeMap::new(),
            disk: None,
            state: HardwareRecording {
                enabled: true,
                measurements: Vec::new(),
                limitations: recorded.limitations,
            },
        };
        sampler.system.refresh_cpu_usage();
        sampler.interfaces = sampler.interface_totals();
        sampler.disk = sampler.disk_totals();
        sampler
    }

    /// Read every measurement over the interval since the last read and
    /// return the samples, and whether a new limitation changed the state.
    /// Reads host counters, so callers run it off the async workers.
    pub(super) fn sample(&mut self) -> (Vec<HardwareMeasurement>, bool) {
        let observed_at = Utc::now();
        let elapsed = self.read_at.elapsed();
        self.read_at = Instant::now();
        let interval = i64::try_from(elapsed.as_millis()).ok().filter(|ms| *ms > 0);
        let interfaces = self.interface_totals();
        let disk = self.disk_totals();
        let mut sample = Sample {
            producer: &self.producer,
            observed_at,
            measurements: Vec::new(),
            limitations: Vec::new(),
        };

        self.system.refresh_cpu_usage();
        match interval.filter(|_| elapsed >= MINIMUM_CPU_UPDATE_INTERVAL) {
            Some(ms) => {
                let usage = f64::from(self.system.global_cpu_usage());
                sample.push(
                    CPU[0],
                    usage,
                    "percent",
                    HardwareScope::Host,
                    None,
                    Some(ms),
                );
                for cpu in self.system.cpus() {
                    sample.push(
                        CPU[1],
                        f64::from(cpu.cpu_usage()),
                        "percent",
                        HardwareScope::Core,
                        Some(cpu.name().to_owned()),
                        Some(ms),
                    );
                }
            }
            None => sample.limit(
                &CPU,
                "the interval since the last sample is too short to measure CPU usage",
            ),
        }

        self.system.refresh_memory();
        let total = self.system.total_memory();
        if total == 0 {
            sample.limit(&MEMORY, "the host reports no memory");
        } else {
            let used = self.system.used_memory();
            for (name, value) in [
                (MEMORY[0], self.system.free_memory()),
                (MEMORY[1], total),
                (MEMORY[2], used),
                (MEMORY[3], self.system.available_memory()),
            ] {
                sample.push(name, value as f64, "bytes", HardwareScope::Host, None, None);
            }
            let percent = used as f64 / total as f64 * 100.0;
            sample.push(
                MEMORY[4],
                percent,
                "percent",
                HardwareScope::Host,
                None,
                None,
            );
        }

        let mut host = None;
        if let Some(ms) = interval {
            for (name, now) in &interfaces {
                let Some(delta) = self
                    .interfaces
                    .get(name)
                    .and_then(|then| delta(*then, *now))
                else {
                    continue;
                };
                for (measurement, value) in NETWORK.into_iter().zip([delta.0, delta.1]) {
                    sample.push(
                        measurement,
                        value as f64,
                        "bytes",
                        HardwareScope::Interface,
                        Some(name.clone()),
                        Some(ms),
                    );
                }
                let (received, sent) = host.unwrap_or((0, 0));
                host = Some((received + delta.0, sent + delta.1));
            }
        }
        match (host, interval) {
            (Some((received, sent)), Some(ms)) => {
                for (measurement, value) in NETWORK.into_iter().zip([received, sent]) {
                    sample.push(
                        measurement,
                        value as f64,
                        "bytes",
                        HardwareScope::Host,
                        None,
                        Some(ms),
                    );
                }
            }
            _ => sample.limit(
                &NETWORK,
                "no network interface has a baseline over this interval",
            ),
        }
        self.interfaces = interfaces;

        if let Some(process) = self.pid.and_then(|pid| self.system.process(pid)) {
            sample.push(
                RESIDENT,
                process.memory() as f64,
                "bytes",
                HardwareScope::Process,
                None,
                None,
            );
            match (
                self.disk.zip(disk).and_then(|(then, now)| delta(then, now)),
                interval,
            ) {
                (Some((read, written)), Some(ms)) => {
                    for (measurement, value) in DISK.into_iter().zip([read, written]) {
                        sample.push(
                            measurement,
                            value as f64,
                            "bytes",
                            HardwareScope::Process,
                            None,
                            Some(ms),
                        );
                    }
                }
                _ => sample.limit(
                    &DISK,
                    "the process disk counters have no baseline over this interval",
                ),
            }
        } else {
            sample.limit(
                &[RESIDENT],
                "the producing process is not visible to the sampler",
            );
            sample.limit(&DISK, "the producing process is not visible to the sampler");
        }
        self.disk = disk;

        let Sample {
            measurements,
            limitations,
            ..
        } = sample;
        let mut changed = false;
        for limitation in limitations {
            // A recurring limitation is already recorded.
            changed |= self.note(limitation);
        }
        (measurements, changed)
    }

    /// Received and sent byte totals of every host interface, refreshed.
    fn interface_totals(&mut self) -> BTreeMap<String, (u64, u64)> {
        self.networks.refresh(true);
        self.networks
            .iter()
            .map(|(name, data)| {
                (
                    name.clone(),
                    (data.total_received(), data.total_transmitted()),
                )
            })
            .collect()
    }

    /// The producing process's read and written disk byte totals, with its
    /// memory refreshed, or `None` when the process is not visible.
    fn disk_totals(&mut self) -> Option<(u64, u64)> {
        let pid = self.pid?;
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_disk_usage(),
        );
        let usage = self.system.process(pid)?.disk_usage();
        Some((usage.total_read_bytes, usage.total_written_bytes))
    }

    /// Queue one sample's `measurements` in `writer`, and the state when
    /// `changed`. Measurements a full queue refuses are recorded as
    /// limitations on the state, which is always queued, so a dropped sample
    /// is inspectable on the Run; hardware never fails the Run's recording.
    pub(super) fn record(
        &mut self,
        writer: &Writer,
        mut measurements: Vec<HardwareMeasurement>,
        mut changed: bool,
    ) {
        if let Err(error) = writer.queue_measurements(&mut measurements) {
            tracing::warn!(
                code = error.code(),
                records = measurements.len(),
                "hardware samples were not queued"
            );
            for sample in measurements {
                changed |= self.note(HardwareLimitation {
                    producer_id: Some(sample.producer_id),
                    measurement: sample.name,
                    reason: QUEUE_FULL.to_owned(),
                    observed_at: sample.observed_at,
                });
            }
        }
        if changed {
            writer.queue_hardware_state(self.state.clone());
        }
    }

    /// Record `limitation` unless this producer already recorded it for the
    /// same measurement and reason, returning whether the state changed.
    fn note(&mut self, limitation: HardwareLimitation) -> bool {
        let recorded = self.state.limitations.iter().any(|recorded| {
            recorded.producer_id == limitation.producer_id
                && recorded.measurement == limitation.measurement
                && recorded.reason == limitation.reason
        });
        if !recorded {
            self.state.limitations.push(limitation);
        }
        !recorded
    }

    /// Sample until `stop` is cancelled, then take a final sample, queueing
    /// every sample and state change in `writer` through [`Self::record`].
    pub(super) async fn run(mut self, writer: Arc<Writer>, stop: CancellationToken) {
        writer.queue_hardware_state(self.state.clone());
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + FIRST_SAMPLE, SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let last = tokio::select! {
                _ = ticker.tick() => false,
                () = stop.cancelled() => true,
            };
            let sampled = tokio::task::spawn_blocking(move || {
                let sample = self.sample();
                (self, sample)
            })
            .await;
            let (measurements, changed);
            (self, (measurements, changed)) = match sampled {
                Ok(sampled) => sampled,
                Err(error) => {
                    tracing::warn!(%error, "the hardware sampler stopped");
                    return;
                }
            };
            self.record(&writer, measurements, changed);
            if last {
                return;
            }
        }
    }
}

/// The measurements and limitations of one sample in the making.
struct Sample<'s> {
    /// Producer identity of every sample.
    producer: &'s str,
    /// When the sample was observed.
    observed_at: DateTime<Utc>,
    /// Measurements read.
    measurements: Vec<HardwareMeasurement>,
    /// Measurements unavailable in this sample.
    limitations: Vec<HardwareLimitation>,
}

impl Sample<'_> {
    /// Add one measurement; a value that is not finite is unavailable.
    fn push(
        &mut self,
        name: &str,
        value: f64,
        unit: &str,
        scope: HardwareScope,
        resource_key: Option<String>,
        sample_interval_ms: Option<i64>,
    ) {
        if !value.is_finite() {
            self.limit(&[name], "the host reported a value that is not finite");
            return;
        }
        self.measurements.push(HardwareMeasurement {
            producer_id: self.producer.to_owned(),
            name: name.to_owned(),
            value,
            observed_at: self.observed_at,
            unit: unit.to_owned(),
            scope,
            resource_key,
            sample_interval_ms,
        });
    }

    /// Report each of `names` unavailable for `reason`.
    fn limit(&mut self, names: &[&str], reason: &str) {
        for name in names {
            self.limitations.push(HardwareLimitation {
                producer_id: Some(self.producer.to_owned()),
                measurement: (*name).to_owned(),
                reason: reason.to_owned(),
                observed_at: self.observed_at,
            });
        }
    }
}

/// Growth of a pair of monotonic counters from `then` to `now`, or `None`
/// when either went backwards, as a reset counter does.
fn delta(then: (u64, u64), now: (u64, u64)) -> Option<(u64, u64)> {
    Some((now.0.checked_sub(then.0)?, now.1.checked_sub(then.1)?))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;
    use wyrd_spec::experiment::{HardwareLimitation, HardwareRecording, HardwareScope};

    use super::{CPU, DISK, MEMORY, NETWORK, RESIDENT, Sampler, delta};
    use crate::experiments::{Metric, Writer};

    /// A sample the full queue refuses is not dropped silently: every
    /// measurement it held is recorded as a limitation on the hardware state,
    /// which is queued, while the accepted metric that filled the queue stays.
    #[test]
    fn a_sample_a_full_queue_refuses_is_recorded_as_a_limitation() {
        let writer = Writer::new(1);
        writer
            .enqueue(1, |queue| {
                queue
                    .metrics
                    .push(Metric::new("loss", 1.0).expect("a valid metric"));
                Ok(())
            })
            .expect("the queue has room for one metric");
        let mut sampler = Sampler::new(HardwareRecording::default());
        let (measurements, changed) = sampler.sample();
        let names: Vec<String> = measurements
            .iter()
            .map(|sample| sample.name.clone())
            .collect();
        assert!(!names.is_empty());

        sampler.record(&writer, measurements, changed);

        let queue = writer.lock();
        assert_eq!(queue.metrics.len(), 1);
        assert!(queue.hardware.is_empty());
        let state = queue
            .hardware_state
            .as_ref()
            .expect("the hardware state is queued");
        for name in names {
            assert!(
                state.limitations.iter().any(|limitation| {
                    limitation.measurement == name
                        && limitation.producer_id.as_deref() == Some(sampler.producer.as_str())
                        && limitation.reason.contains("queue was full")
                }),
                "{name} is recorded as not delivered"
            );
        }
    }

    /// A sample taken before CPU usage has an interval reports CPU
    /// unavailable instead of zero, still measures memory, and records a
    /// recurring limitation once.
    #[test]
    fn a_sample_too_soon_reports_cpu_unavailable_never_zero() {
        let mut sampler = Sampler::new(HardwareRecording::default());

        let (measurements, changed) = sampler.sample();

        assert!(changed);
        assert!(sampler.state.enabled);
        assert!(
            !measurements
                .iter()
                .any(|sample| CPU.contains(&sample.name.as_str()))
        );
        for name in CPU {
            assert!(
                sampler.state.limitations.iter().any(|limitation| {
                    limitation.measurement == name
                        && limitation.producer_id.as_deref() == Some(sampler.producer.as_str())
                }),
                "{name} is unavailable"
            );
        }
        for name in MEMORY.into_iter().chain([RESIDENT]) {
            assert!(
                measurements.iter().any(|sample| sample.name == name),
                "{name}"
            );
        }
        sampler.sample();
        for name in CPU {
            let recorded = sampler
                .state
                .limitations
                .iter()
                .filter(|limitation| limitation.measurement == name)
                .count();
            assert_eq!(recorded, 1, "{name} is reported once");
        }
    }

    /// A sample over a real interval accounts for every portable field: it
    /// is measured with its unit, scope and interval, all within the
    /// published contract, or, when this host cannot observe it, reported as
    /// a limitation instead of a value.
    #[test]
    fn a_sample_over_an_interval_accounts_for_every_portable_field() {
        let mut sampler = Sampler::new(HardwareRecording::default());
        // The interval the sample covers; nothing waits on another thread.
        std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL + Duration::from_millis(50));

        let (measurements, _) = sampler.sample();

        for sample in &measurements {
            sample.validate().expect("every sample is valid");
            assert_eq!(sample.producer_id, sampler.producer);
        }
        let limited = |name: &str| {
            sampler
                .state
                .limitations
                .iter()
                .any(|limitation| limitation.measurement == name)
        };
        let accounted = |name: &str, scope: HardwareScope, unit: &str, interval: bool| {
            let sample = measurements
                .iter()
                .find(|sample| sample.name == name && sample.scope == scope);
            match sample {
                Some(sample) => {
                    assert!(!limited(name), "{name} is measured and unavailable");
                    assert_eq!(sample.unit, unit, "{name}");
                    assert_eq!(
                        sample.sample_interval_ms.is_some_and(|ms| ms > 0),
                        interval,
                        "{name}"
                    );
                    if scope == HardwareScope::Core {
                        assert!(sample.resource_key.is_some(), "{name} names its core");
                    }
                }
                None => assert!(limited(name), "{name} is neither measured nor unavailable"),
            }
        };
        accounted(CPU[0], HardwareScope::Host, "percent", true);
        accounted(CPU[1], HardwareScope::Core, "percent", true);
        for name in NETWORK {
            accounted(name, HardwareScope::Host, "bytes", true);
        }
        for name in DISK {
            accounted(name, HardwareScope::Process, "bytes", true);
        }
        accounted(RESIDENT, HardwareScope::Process, "bytes", false);
        for name in MEMORY {
            let unit = if name == MEMORY[4] {
                "percent"
            } else {
                "bytes"
            };
            accounted(name, HardwareScope::Host, unit, false);
        }
    }

    /// A counter that went backwards, as a reset one does, has no interval
    /// value; one that grew has its growth.
    #[test]
    fn counters_that_go_backwards_are_unavailable() {
        assert_eq!(delta((1, 2), (4, 6)), Some((3, 4)));
        assert_eq!(delta((5, 5), (3, 9)), None);
    }

    /// A resumed sampler keeps the limitations the Run already recorded and
    /// reports itself enabled.
    #[test]
    fn a_resumed_sampler_keeps_recorded_limitations() {
        let recorded = HardwareLimitation {
            producer_id: Some("other-host/1".to_owned()),
            measurement: CPU[0].to_owned(),
            reason: "an earlier producer could not measure it".to_owned(),
            observed_at: Utc::now(),
        };

        let sampler = Sampler::new(HardwareRecording {
            enabled: false,
            measurements: Vec::new(),
            limitations: vec![recorded.clone()],
        });

        assert!(sampler.state.enabled);
        assert_eq!(sampler.state.limitations, [recorded]);
    }
}
