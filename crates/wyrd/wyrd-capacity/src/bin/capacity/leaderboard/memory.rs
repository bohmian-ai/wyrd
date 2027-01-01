//! Peak sampled stack PSS: the proportional set size of every process in a
//! gateway's stack, summed at each instant, and the highest complete sum.
//!
//! Each sample walks a `/proc` directory from the stack's root processes to
//! all their descendants and reads `Pss:` of every member's `smaps_rollup`
//! once, so a page shared only inside the stack counts once in the sum.
//! Separate processes' peaks are never added together: they need not
//! coincide. A process that cannot be read makes its sample incomplete, and
//! one incomplete sample leaves the window without a figure. The collector
//! only reads; where there is no `/proc`, as on macOS, the reading is
//! unavailable.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::leaderboard::Result;

/// Pause between two samples of a stack.
pub const INTERVAL: Duration = Duration::from_millis(500);

/// Times one sample is taken again when a process exits while it is read.
const ATTEMPTS: usize = 3;

/// Bytes in one KiB of `smaps_rollup`'s figures and one MiB of a report's.
const KIB_PER_MIB: f64 = 1_024.0;

/// What a window's samples established.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Memory {
    /// Every sample covered every process.
    Peak(Peak),
    /// No figure may be reported, and why.
    Unavailable(String),
}

/// A window's complete samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Peak {
    /// Where the figures came from.
    pub source: String,
    /// Milliseconds between samples; a shorter peak goes unseen.
    pub interval_ms: u64,
    /// Samples taken.
    pub samples: u64,
    /// Most processes in one sample.
    pub processes: usize,
    /// The first sample: memory the stack held as the window opened, MiB.
    pub opening_mib: f64,
    /// The highest complete sum, MiB.
    pub highest_mib: f64,
    /// Mean milliseconds one sample took to collect.
    pub sample_ms: f64,
}

/// One instant's sum over a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Summed PSS, KiB.
    pub pss_kib: u64,
    /// Processes summed.
    pub processes: usize,
}

/// A reader of one stack's memory.
pub struct Collector {
    /// The `/proc` directory to read.
    proc: PathBuf,
    /// Process ids every member descends from.
    roots: Vec<u32>,
}

impl Collector {
    /// A collector of `roots` and all their descendants, as `proc` lists
    /// them.
    pub const fn new(proc: PathBuf, roots: Vec<u32>) -> Self {
        Self { proc, roots }
    }

    /// Sums the stack's PSS now, reading each process once.
    ///
    /// # Errors
    ///
    /// Returns an error when a root is gone or any member cannot be read
    /// after [`ATTEMPTS`] tries, so the sum would be incomplete.
    pub fn sample(&self) -> Result<Sample> {
        let mut last = None;
        for _ in 0..ATTEMPTS {
            match self.attempt() {
                Ok(sample) => return Ok(sample),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| "no sample was taken".into()))
    }

    /// One try at [`Self::sample`].
    ///
    /// # Errors
    ///
    /// As [`Self::sample`], including for a process that exited mid-walk.
    fn attempt(&self) -> Result<Sample> {
        let members = self.members()?;
        let mut pss_kib = 0;
        for pid in &members {
            let path = self.proc.join(pid.to_string()).join("smaps_rollup");
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            pss_kib += pss(&text).ok_or_else(|| format!("{} has no Pss", path.display()))?;
        }
        Ok(Sample {
            pss_kib,
            processes: members.len(),
        })
    }

    /// The live processes that are a root or descend from one. Zombies hold
    /// no memory and are left out.
    ///
    /// # Errors
    ///
    /// Returns an error when `/proc` cannot be listed or a root is gone.
    fn members(&self) -> Result<BTreeSet<u32>> {
        let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut live = BTreeSet::new();
        for entry in std::fs::read_dir(&self.proc)? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let stat = match std::fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("process {pid}: {error}").into()),
            };
            let (state, parent) =
                state_and_parent(&stat).ok_or_else(|| format!("process {pid}: unreadable stat"))?;
            children.entry(parent).or_default().push(pid);
            if state != "Z" {
                live.insert(pid);
            }
        }
        let mut members = BTreeSet::new();
        let mut pending = self.roots.clone();
        for root in &self.roots {
            if !live.contains(root) {
                return Err(format!("stack process {root} is not running").into());
            }
        }
        while let Some(pid) = pending.pop() {
            pending.extend(children.get(&pid).into_iter().flatten());
            if live.contains(&pid) {
                members.insert(pid);
            }
        }
        Ok(members)
    }

    /// Samples every [`INTERVAL`] for `window`, blocking the calling thread.
    pub fn observe(&self, window: Duration) -> Memory {
        if !self.proc.join("self").exists() {
            return Memory::Unavailable(format!("this host has no {}", self.proc.display()));
        }
        let started = Instant::now();
        let mut samples = Vec::new();
        let mut spent = Duration::ZERO;
        while started.elapsed() < window {
            let sampling = Instant::now();
            samples.push(self.sample());
            spent += sampling.elapsed();
            std::thread::sleep(INTERVAL.saturating_sub(sampling.elapsed()));
        }
        summarize(&samples, spent, &self.proc)
    }
}

/// The figure `samples` establish: the highest sum when every one is
/// complete, and none otherwise.
fn summarize(samples: &[Result<Sample>], spent: Duration, proc: &Path) -> Memory {
    let complete: Vec<Sample> = samples.iter().flatten().copied().collect();
    if let Some(error) = samples.iter().find_map(|sample| sample.as_ref().err()) {
        return Memory::Unavailable(format!(
            "{} of {} samples did not cover every process: {error}",
            samples.len() - complete.len(),
            samples.len()
        ));
    }
    let (Some(opening), Some(peak)) = (
        complete.first(),
        complete.iter().max_by_key(|sample| sample.pss_kib),
    ) else {
        return Memory::Unavailable("no sample was taken".to_owned());
    };
    Memory::Peak(Peak {
        source: format!("{}/<pid>/smaps_rollup Pss", proc.display()),
        interval_ms: u64::try_from(INTERVAL.as_millis()).unwrap_or(u64::MAX),
        samples: complete.len() as u64,
        processes: complete
            .iter()
            .map(|sample| sample.processes)
            .max()
            .unwrap_or_default(),
        opening_mib: opening.pss_kib as f64 / KIB_PER_MIB,
        highest_mib: peak.pss_kib as f64 / KIB_PER_MIB,
        sample_ms: spent.as_secs_f64() * 1e3 / complete.len() as f64,
    })
}

/// The `Pss:` figure of a `smaps_rollup`, KiB; never `Pss_Anon:` or another
/// part of it.
fn pss(rollup: &str) -> Option<u64> {
    rollup
        .lines()
        .find_map(|line| line.strip_prefix("Pss:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()
}

/// The state letter and parent id of a `/proc/<pid>/stat` line, read after
/// the command name, which may itself hold spaces and parentheses.
fn state_and_parent(stat: &str) -> Option<(&str, u32)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    Some((fields.next()?, fields.next()?.parse().ok()?))
}

/// Megabytes three processes share, and one then allocates alone, in
/// [`check`].
const CHECK_MIB: [f64; 2] = [64.0, 32.0];

/// Most a [`check`] step may differ from what was allocated, MiB.
const CHECK_TOLERANCE_MIB: f64 = 4.0;

/// The [`check`] workload: a parent and three children mapping the same
/// pages, stepping on each line of stdin and answering each step.
const CHECK_PROGRAM: &str = r#"
import mmap, os, sys
SHARED, PRIVATE = 64 << 20, 32 << 20
shared = mmap.mmap(-1, SHARED)
def touch(memory, size):
    for page in range(0, size, mmap.PAGESIZE):
        memory[page] = 1
pipes = []
for child in range(3):
    (take, give), (heard, answer) = os.pipe(), os.pipe()
    if os.fork() == 0:
        os.close(give)
        os.read(take, 1)
        touch(shared, SHARED)
        os.write(answer, b"x")
        os.read(take, 1)
        if child == 0:
            private = mmap.mmap(-1, PRIVATE, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
            touch(private, PRIVATE)
        os.write(answer, b"x")
        os.read(take, 1)
        os._exit(0)
    os.close(take)
    pipes.append((give, heard))
print("ready", flush=True)
for _ in range(2):
    sys.stdin.readline()
    for give, heard in pipes:
        os.write(give, b"x")
    for give, heard in pipes:
        os.read(heard, 1)
    print("stepped", flush=True)
sys.stdin.readline()
"#;

/// Proves the collector on this host's real `/proc` with processes of known
/// memory: pages three processes touch count once, a private allocation
/// adds to the sum, and a stack with an unreadable process yields no
/// figure. Returns the two measured increases, MiB.
///
/// # Errors
///
/// Returns an error when the host has no `/proc`, the workload cannot run,
/// or the collector miscounts.
pub fn check() -> Result<[f64; 2]> {
    let proc = PathBuf::from("/proc");
    if !proc.join("self").exists() {
        return Err("this host has no /proc".into());
    }
    let mut workload = Command::new("python3")
        .args(["-I", "-c", CHECK_PROGRAM])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let measured = measure(&proc, &mut workload);
    let _ = workload.kill();
    let _ = workload.wait();
    let increases = measured?;
    for (increase, expected) in increases.iter().zip(CHECK_MIB) {
        if (increase - expected).abs() > CHECK_TOLERANCE_MIB {
            return Err(
                format!("a {expected} MiB allocation measured as {increase:.1} MiB").into(),
            );
        }
    }
    Ok(increases)
}

/// Steps `workload` and returns how much each step added, MiB.
///
/// # Errors
///
/// Returns an error when the workload stops answering, a sample is
/// incomplete, or a stack naming an absent process still gets a figure.
fn measure(proc: &Path, workload: &mut std::process::Child) -> Result<[f64; 2]> {
    let mut input = workload.stdin.take().ok_or("no workload stdin")?;
    let mut output = BufReader::new(workload.stdout.take().ok_or("no workload stdout")?);
    let mut answered = move || -> Result<()> {
        let mut line = String::new();
        if output.read_line(&mut line)? == 0 {
            return Err("the memory workload stopped".into());
        }
        Ok(())
    };
    let collector = Collector::new(proc.to_path_buf(), vec![workload.id()]);
    answered()?;
    let mut held = collector.sample()?;
    let mut increases = [0.0; 2];
    for increase in &mut increases {
        input.write_all(b"\n")?;
        answered()?;
        let sample = collector.sample()?;
        *increase = (sample.pss_kib as f64 - held.pss_kib as f64) / KIB_PER_MIB;
        held = sample;
    }
    let absent = Collector::new(proc.to_path_buf(), vec![workload.id(), u32::MAX]);
    if absent.sample().is_ok() {
        return Err("an absent process still produced a figure".into());
    }
    Ok(increases)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::{Collector, Memory, Sample, summarize};

    /// Writes process `pid` under `proc` with `parent`, `state` and `pss`.
    fn process(proc: &Path, pid: u32, parent: u32, state: &str, pss: Option<u64>) {
        let directory = proc.join(pid.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        let stat = format!("{pid} (kong: (worker) 1) {state} {parent} 1 1 0");
        std::fs::write(directory.join("stat"), stat).unwrap();
        if let Some(pss) = pss {
            let rollup = format!(
                "5581-7ffd ---p 00000000 00:00 0 [rollup]\nRss: 9999 kB\nPss:   {pss} kB\n\
                 Pss_Dirty:  7 kB\nPss_Anon:   5 kB\n"
            );
            std::fs::write(directory.join("smaps_rollup"), rollup).unwrap();
        }
    }

    /// A sample sums each root and descendant once, leaves out processes of
    /// other parents and zombies, and is refused when any member or root
    /// cannot be read.
    ///
    /// # Panics
    ///
    /// Panics when coverage is wrong or an incomplete sum is accepted.
    #[test]
    fn a_sample_covers_every_process_of_the_stack_or_is_refused() {
        let proc = tempfile::tempdir().unwrap();
        process(proc.path(), 1, 0, "S", Some(50_000));
        process(proc.path(), 10, 1, "S", Some(1_000));
        process(proc.path(), 11, 10, "S", Some(200));
        process(proc.path(), 12, 11, "R", Some(30));
        process(proc.path(), 13, 10, "Z", None);
        process(proc.path(), 20, 1, "S", Some(4));
        let collector = Collector::new(proc.path().into(), vec![10, 11, 20]);
        assert_eq!(
            collector.sample().unwrap(),
            Sample {
                pss_kib: 1_234,
                processes: 4
            }
        );
        process(proc.path(), 14, 12, "S", None);
        assert!(collector.sample().is_err(), "an unreadable worker");
        let gone = Collector::new(proc.path().into(), vec![20, 99]);
        assert!(gone.sample().is_err(), "a stopped service");
    }

    /// The peak is the highest sum at one instant, never the sum of two
    /// processes' separate peaks, and one incomplete sample withholds it.
    ///
    /// # Panics
    ///
    /// Panics when separate peaks are added or a partial window reports.
    #[test]
    fn the_peak_is_one_instants_complete_sum() {
        let proc = tempfile::tempdir().unwrap();
        let collector = Collector::new(proc.path().into(), vec![1, 2]);
        let mut samples = Vec::new();
        for (database, gateway) in [(1_024, 7_168), (6_144, 1_024), (2_048, 2_048)] {
            process(proc.path(), 1, 0, "S", Some(database));
            process(proc.path(), 2, 0, "S", Some(gateway));
            samples.push(collector.sample());
        }
        let Memory::Peak(peak) = summarize(&samples, Duration::ZERO, proc.path()) else {
            panic!("three complete samples");
        };
        assert!((peak.highest_mib - 8.0).abs() < f64::EPSILON, "{peak:?}");
        assert!((peak.opening_mib - 8.0).abs() < f64::EPSILON);
        std::fs::remove_file(proc.path().join("2/smaps_rollup")).unwrap();
        samples.push(collector.sample());
        assert!(matches!(
            summarize(&samples, Duration::ZERO, proc.path()),
            Memory::Unavailable(reason) if reason.starts_with("1 of 4 samples")
        ));
        let absent = Collector::new(proc.path().join("none"), vec![1]);
        assert!(matches!(
            absent.observe(Duration::from_secs(9)),
            Memory::Unavailable(_)
        ));
    }
}
