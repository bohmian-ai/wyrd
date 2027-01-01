//! The same synthetic document questions through four
//! gateways and straight to the provider, buffered and streaming, run
//! through `mise run benchmark:gateway:leaderboard`.
//!
//! Each path in turn is deployed with its required services, must refuse an
//! invalid key and a key without model access, then takes the same
//! open-loop schedule in both modes ([`client`]). Streaming starts only once
//! its persisted records account for every buffered call, and it is removed
//! before the next path starts ([`stack`]). The simulated provider ([`provider`])
//! and the gateways run under agents ([`agent`]) on this machine for
//! `--smoke`, and on their own Linux hosts for a pilot or official run.
//!
//! A run saves `record.json`, `documents.json` and `tables.md` under
//! [`DIRECTORY`]. The record holds only observations; what they prove
//! ([`record`]), what a pilot decides ([`pilot`]) and both tables
//! ([`table`]) are computed from it each time. These records are not
//! experiment records: nothing here enters `benchmarks/history/`, and the
//! experiment readers refuse them.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

mod agent;
mod client;
mod corpus;
mod memory;
mod pilot;
mod provider;
mod record;
mod stack;
mod table;

use std::path::{Path as FilePath, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser as _;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wyrd_capacity::experiment::{DRIVER_CORES, Source};

use crate::agent::{Command, Deployed, LOGS_GIVEN_UP_AFTER, Logged, Observed, Peer, identify};
use crate::client::{Client, Endpoint, Loaded};
use crate::corpus::{CALLERS, Corpus};
use crate::pilot::{Decision, decide};
use crate::record::{
    CLOCK, Denial, Followed, Kind, Log, METHOD, Machines, PathRecord, Product, Receipt, Record,
    Refused, Run, STARTING_RATE, Workload, workload,
};
use crate::stack::{contained_loopback, sha256_file};
use crate::table::Sort;

/// Every leaderboard step's result.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Where runs are saved, under the repository root.
pub const DIRECTORY: &str = "target/benchmarks/leaderboard";

/// The smoke's requests per second, and warmup and measured seconds.
const SMOKE: (f64, [u64; 2]) = (5.0, [2, 5]);

/// Port the simulated provider listens on.
const PROVIDER_PORT: u16 = 19_090;

/// One way a call reaches the provider, in the order a forward run visits
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Path {
    /// Straight to the provider.
    Control,
    /// Through Wyrd.
    Wyrd,
    /// Through LiteLLM Proxy.
    #[serde(rename = "litellm")]
    LiteLlm,
    /// Through Maxim Bifrost, unrelated to Wyrd's own Bifrost.
    MaximBifrost,
    /// Through Kong AI Gateway.
    Kong,
}

impl Path {
    /// Every path in forward order.
    pub const ALL: [Self; 5] = [
        Self::Control,
        Self::Wyrd,
        Self::LiteLlm,
        Self::MaximBifrost,
        Self::Kong,
    ];

    /// Its configuration directory and Compose project suffix.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Wyrd => "wyrd",
            Self::LiteLlm => "litellm",
            Self::MaximBifrost => "maxim-bifrost",
            Self::Kong => "kong",
        }
    }
}

impl std::fmt::Display for Path {
    /// Writes the product's public name.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Control => "Provider only",
            Self::Wyrd => "Wyrd",
            Self::LiteLlm => "LiteLLM Proxy",
            Self::MaximBifrost => "Maxim Bifrost",
            Self::Kong => "Kong AI Gateway",
        })
    }
}

/// How an answer is returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// As one JSON response.
    Buffered,
    /// As server-sent events.
    Streaming,
}

impl Mode {
    /// Both modes in the order every path runs them.
    pub const ALL: [Self; 2] = [Self::Buffered, Self::Streaming];
}

impl std::fmt::Display for Mode {
    /// Writes the mode's lowercase name.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Buffered => "buffered",
            Self::Streaming => "streaming",
        })
    }
}

/// Compares four AI gateways and a provider-only control on one workload.
/// There is no option to change the rate or workload, or to select or tune
/// one product: every path always gets the same.
#[derive(Debug, clap::Parser)]
#[command(name = "leaderboard", group = clap::ArgGroup::new("what").required(true))]
struct Arguments {
    /// Prove the whole workflow on this machine: 5 requests/s for 2 s of
    /// warmup and 5 s of measurement. Never ranks.
    #[arg(long, group = "what", conflicts_with_all = ["after", "gateway_host", "provider_host", "zone", "reversed"])]
    smoke: bool,
    /// Validate the common rate on Linux hosts, with rankings hidden.
    #[arg(long, group = "what", requires_all = ["gateway_host", "provider_host", "zone"])]
    pilot: bool,
    /// Run officially at the rate this pilot record validated.
    #[arg(long, group = "what", value_name = "PILOT_RECORD", conflicts_with = "after", requires_all = ["gateway_host", "provider_host", "zone"])]
    official: Option<PathBuf>,
    /// Regenerate the tables from saved records: one pass, or both orders.
    #[arg(long, group = "what", value_name = "RECORD", num_args = 1..)]
    report: Vec<PathBuf>,
    /// Pilot at half the rate because this pilot ran out of capacity.
    #[arg(long, value_name = "PILOT_RECORD", requires = "pilot")]
    after: Option<PathBuf>,
    /// `ssh` destination of the 16 vCPU, 32 GiB gateway host.
    #[arg(long, value_name = "HOST")]
    gateway_host: Option<String>,
    /// `ssh` destination of the provider host.
    #[arg(long, value_name = "HOST")]
    provider_host: Option<String>,
    /// The zone all three hosts are in.
    #[arg(long)]
    zone: Option<String>,
    /// Visit the paths in reversed order, to confirm a close result.
    #[arg(long, conflicts_with = "report")]
    reversed: bool,
    /// Order of the regenerated tables.
    #[arg(long, value_enum, default_value_t, requires = "report")]
    sort: Sort,
}

/// Runs the command the arguments name from the repository root.
///
/// The runtime has one worker per core of [`DRIVER_CORES`] rather than one
/// per host CPU, so the cores a run's driver and provider are judged against
/// are also the most they can use.
fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(usize::from(DRIVER_CORES))
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("leaderboard: cannot start the Tokio runtime: {error}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) = wyrd_capacity::capacity::install_tracing() {
        eprintln!("leaderboard: cannot install the tracing registry: {error}");
        return ExitCode::from(2);
    }
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    ExitCode::from(runtime.block_on(Box::pin(command(&arguments, &root))))
}

/// Runs `arguments` (program name first) from `root` and returns the exit
/// code: 0 when a run held everywhere, or a report was made; 2 otherwise.
async fn command(arguments: &[String], root: &FilePath) -> u8 {
    if arguments.get(1).map(String::as_str) == Some("agent") {
        return report_failure(agent::serve(root).await.map(|()| 0));
    }
    let parsed = match Arguments::try_parse_from(arguments) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() { 2 } else { 0 };
        }
    };
    if !parsed.report.is_empty() {
        return report_failure(regenerate(&parsed.report, parsed.sort).map(|text| {
            print!("{text}");
            0
        }));
    }
    report_failure(run(&parsed, arguments, root).await)
}

/// The exit code of `result`, printing why it failed.
fn report_failure(result: Result<u8>) -> u8 {
    result.unwrap_or_else(|error| {
        eprintln!("leaderboard: {error}");
        2
    })
}

/// Reads one saved record.
///
/// # Errors
///
/// Returns an error when the file cannot be read or is not a leaderboard
/// record.
fn read(path: &FilePath) -> Result<Record> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not a leaderboard record: {error}", path.display()).into())
}

/// The tables and any pilot decision of the records at `paths`.
///
/// # Errors
///
/// As [`read`].
fn regenerate(paths: &[PathBuf], sort: Sort) -> Result<String> {
    let records = paths
        .iter()
        .map(|path| read(path))
        .collect::<Result<Vec<_>>>()?;
    let mut text = table::render(&records, sort);
    for record in records.iter().filter(|record| record.kind == Kind::Pilot) {
        text.push_str(&decision(record)?);
    }
    Ok(text)
}

/// The decision a pilot record publishes.
///
/// # Errors
///
/// Returns an error when it cannot be encoded.
fn decision(record: &Record) -> Result<String> {
    Ok(format!(
        "\n## Pilot decision\n\n{}\n",
        serde_json::to_string_pretty(&decide(record))?
    ))
}

/// What an earlier pilot allows this run: its record, and the rate to run
/// at.
struct Validated {
    /// The pilot's record.
    record: Record,
    /// How the run's own record names it, with the one rate it allows.
    followed: Followed,
}

impl Validated {
    /// Reads the pilot at `path` for an official run, or for the one
    /// half-rate `retry` when its decision is that capacity ran out.
    ///
    /// # Errors
    ///
    /// Returns an error when the record decides anything else.
    fn by(path: &FilePath, retry: bool) -> Result<Self> {
        let record = read(path)?;
        let rate = match decide(&record) {
            Decision::Freeze { rate } if !retry => rate,
            Decision::Retry { rate, .. } if retry => rate,
            other => {
                return Err(format!(
                    "that pilot does not allow this run; it decided {}",
                    serde_json::to_string(&other)?
                )
                .into());
            }
        };
        Ok(Self {
            record,
            followed: Followed {
                sha256: sha256_file(path)?,
                rate,
            },
        })
    }
}

/// Runs every path, saves the record and prints its tables.
///
/// # Errors
///
/// Returns an error when the hosts or an earlier pilot do not allow the
/// run, or the record cannot be saved. A path's own failure is recorded.
async fn run(arguments: &Arguments, given: &[String], root: &FilePath) -> Result<u8> {
    wyrd_tls::install_crypto_provider()?;
    let kind = match (&arguments.official, arguments.pilot) {
        (Some(_), _) => Kind::Official,
        (None, true) => Kind::Pilot,
        (None, false) => Kind::Smoke,
    };
    let validated = match (&arguments.official, &arguments.after) {
        (Some(pilot), _) => Some(Validated::by(pilot, false)?),
        (None, Some(pilot)) => Some(Validated::by(pilot, true)?),
        (None, None) => None,
    };
    let (rate, clock) = match kind {
        Kind::Smoke => SMOKE,
        _ => (
            validated
                .as_ref()
                .map_or(STARTING_RATE, |pilot| pilot.followed.rate),
            CLOCK,
        ),
    };
    let corpus = Arc::new(Corpus::new());
    let started_at = chrono::Utc::now();
    let started = Instant::now();
    let source = Source::detect(root, false);
    let mut session = Session {
        kind,
        gateway: Peer::start(root, arguments.gateway_host.as_deref())?,
        provider: Peer::start(root, arguments.provider_host.as_deref())?,
        gateway_host: reachable(arguments.gateway_host.as_deref()),
        provider_host: arguments.provider_host.clone(),
        credential: format!("sk-provider-{}", Uuid::new_v4().simple()),
        workload: workload(&corpus, rate, clock),
        corpus,
        reference: validated.as_ref().map(|pilot| pilot.record.clone()),
    };
    let outcome = tokio::select! {
        outcome = session.run(arguments.reversed, arguments.zone.clone()) => outcome,
        _ = tokio::signal::ctrl_c() => Err("interrupted; removing what was deployed".into()),
    };
    let workload = session.workload.clone();
    let corpus = Arc::clone(&session.corpus);
    let closed = [
        session.gateway.close().await,
        session.provider.close().await,
    ];
    let (machines, paths) = outcome?;
    for closed in closed {
        closed?;
    }
    let mut record = Record {
        id: Uuid::now_v7(),
        method: METHOD,
        kind,
        command: format!(
            "mise run benchmark:gateway:leaderboard -- {}",
            given.get(1..).unwrap_or_default().join(" ")
        ),
        started_at,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        traffic_seconds: (workload.warmup_seconds + workload.measured_seconds)
            * (Path::ALL.len() * Mode::ALL.len()) as u64,
        source,
        profile: std::env::var("WYRD_LEADERBOARD_BUILD_PROFILE")
            .unwrap_or_else(|_| "dist".to_owned()),
        // What `scripts/build.sh bundle`, the only build of this server, passes.
        features: "cloud".to_owned(),
        machines,
        workload,
        pilot: validated.map(|pilot| pilot.followed),
        paths,
    };
    save(&mut record, &corpus, root, started)
}

/// Saves `record` with its documents and tables, prints them, and returns
/// the run's exit code. The record's elapsed time runs from `started`
/// through writing it and both tables once; both are then written again to
/// state it.
///
/// # Errors
///
/// Returns an error when a file cannot be written.
fn save(record: &mut Record, corpus: &Corpus, root: &FilePath, started: Instant) -> Result<u8> {
    let directory = root
        .join(DIRECTORY)
        .join(record.started_at.format("%Y%m%dT%H%M%SZ").to_string());
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join("documents.json"),
        corpus.document().to_string(),
    )?;
    let write = |record: &Record| -> Result<String> {
        let path = directory.join("record.json");
        std::fs::write(&path, serde_json::to_vec(record)?)?;
        // Read back, so what is shown is what was saved.
        let text = regenerate(std::slice::from_ref(&path), Sort::Rank)?;
        std::fs::write(directory.join("tables.md"), &text)?;
        Ok(text)
    };
    write(record)?;
    record.elapsed_seconds = started.elapsed().as_secs_f64();
    let text = write(record)?;
    println!("{text}\nSaved {}", directory.display());
    let faults = record.faults();
    for fault in &faults {
        eprintln!("FAILED {fault}");
    }
    Ok(if faults.is_empty() { 0 } else { 2 })
}

/// The name this machine reaches `host` by: the part of an `ssh`
/// destination after any user, or loopback for none.
fn reachable(host: Option<&str>) -> String {
    host.map_or("127.0.0.1", |host| {
        host.rsplit_once('@').map_or(host, |(_, name)| name)
    })
    .to_owned()
}

/// One run in progress.
struct Session {
    /// Why it is made.
    kind: Kind,
    /// The agent deploying gateways.
    gateway: Peer,
    /// The agent serving the provider.
    provider: Peer,
    /// The gateway host's name from here.
    gateway_host: String,
    /// The provider's `ssh` destination, when it is not this machine.
    provider_host: Option<String>,
    /// The synthetic credential the provider takes.
    credential: String,
    /// What every path is offered.
    workload: Workload,
    /// The questions.
    corpus: Arc<Corpus>,
    /// The pilot this run follows, whose products it must match.
    reference: Option<Record>,
}

impl Session {
    /// Runs every path in order and returns the machines and what each path
    /// observed.
    ///
    /// # Errors
    ///
    /// Returns an error when the hosts are unfit or the provider cannot
    /// serve; nothing has been loaded then.
    async fn run(
        &mut self,
        reversed: bool,
        zone: Option<String>,
    ) -> Result<(Machines, Vec<PathRecord>)> {
        let machines = Machines {
            driver: identify()?,
            gateway: self.gateway.ask(&Command::Identify).await?,
            provider: self.provider.ask(&Command::Identify).await?,
            zone,
        };
        if self.kind != Kind::Smoke {
            let unfit = machines.unfit();
            if !unfit.is_empty() {
                return Err(unfit.join("; ").into());
            }
        }
        // Loopback on one machine; only separate hosts need a public bind.
        let address = self
            .provider_host
            .as_ref()
            .map_or("127.0.0.1", |_| "0.0.0.0");
        let _port: u16 = self
            .provider
            .ask(&Command::Serve {
                bind: format!("{address}:{PROVIDER_PORT}"),
                credential: self.credential.clone(),
            })
            .await?;
        let memory_check = self
            .gateway
            .ask::<[f64; 2]>(&Command::CheckMemory)
            .await
            .map_err(|error| error.to_string());
        let mut order = Path::ALL;
        if reversed {
            order.reverse();
        }
        let mut paths = Vec::new();
        for path in order {
            eprintln!("{path}: starting");
            let mut ran = PathRecord {
                path,
                product: Product::default(),
                denials: Vec::new(),
                runs: Vec::new(),
                memory_check: memory_check.clone(),
                left_behind: None,
                failure: None,
            };
            if let Err(error) = self.visit(&mut ran).await {
                // One line, so it stays one reason in a table.
                ran.failure = Some(error.to_string().replace('\n', " "));
            }
            match self.gateway.ask(&Command::Remove).await {
                Ok(left) => ran.left_behind = Some(left),
                Err(error) => eprintln!("{path}: teardown is unconfirmed: {error}"),
            }
            paths.push(ran);
            if paths
                .last()
                .is_some_and(|ran| ran.left_behind.as_deref() != Some(&[]))
            {
                // A second stack beside a leftover one would share its host.
                break;
            }
        }
        Ok((machines, paths))
    }

    /// Deploys `ran`'s path, checks its denials and loads both modes,
    /// keeping everything observed even when a later step fails. A gateway
    /// whose buffered run does not reconcile is never asked to stream, so
    /// nothing it still holds can reach the streaming run.
    ///
    /// # Errors
    ///
    /// Returns the first failure.
    async fn visit(&mut self, ran: &mut PathRecord) -> Result<()> {
        let path = ran.path;
        let (host, endpoint) = if path == Path::Control {
            ran.product = Product {
                version: "simulated provider".to_owned(),
                ..Product::default()
            };
            let endpoint = Endpoint {
                port: PROVIDER_PORT,
                key_header: "authorization".to_owned(),
                key_prefix: "Bearer ".to_owned(),
                id_header: "x-request-id".to_owned(),
                model: provider::MODEL.to_owned(),
                callers: vec![self.credential.clone(); CALLERS],
                outsider: String::new(),
            };
            (reachable(self.provider_host.as_deref()), endpoint)
        } else {
            let deployed: Deployed = self
                .gateway
                .ask(&Command::Deploy {
                    path,
                    provider_urls: self.provider_urls(),
                    credential: self.credential.clone(),
                })
                .await?;
            ran.product = deployed.product;
            (self.gateway_host.clone(), deployed.endpoint)
        };
        if let Some(reference) = &self.reference {
            unchanged(reference, ran, &self.workload)?;
        }
        if endpoint.callers.len() != CALLERS {
            return Err("the gateway has the wrong number of callers".into());
        }
        let mut secrets = endpoint.callers.clone();
        secrets.push(endpoint.outsider.clone());
        secrets.retain(|secret| !secret.is_empty() && *secret != self.credential);
        let _: () = self.provider.ask(&Command::Watch { secrets }).await?;
        let client = Client::new(&host, endpoint.clone(), Arc::clone(&self.corpus))?;
        if path != Path::Control {
            self.deny(&client, &endpoint, ran).await?;
        }
        for mode in Mode::ALL {
            eprintln!("{path}: {mode}");
            let (run, logs) = self.load(&client, path, mode).await?;
            ran.runs.push(run);
            if path != Path::Control && !reconciled(ran, logs, &self.workload) {
                eprintln!("{path}: {mode} did not reconcile");
                break;
            }
        }
        Ok(())
    }

    /// The provider as a container and as a native process on the gateway
    /// host reach it.
    fn provider_urls(&self) -> [String; 2] {
        let hosts = match &self.provider_host {
            Some(host) => [(); 2].map(|()| reachable(Some(host))),
            None => [contained_loopback().to_owned(), "127.0.0.1".to_owned()],
        };
        hosts.map(|host| format!("http://{host}:{PROVIDER_PORT}"))
    }

    /// Sends one call with an unknown key and one with a key whose model is
    /// another, and records how each was answered and what the provider had
    /// received.
    ///
    /// # Errors
    ///
    /// Returns an error when the gateway does not answer or the provider's
    /// receipts cannot be read.
    async fn deny(
        &mut self,
        client: &Client,
        endpoint: &Endpoint,
        ran: &mut PathRecord,
    ) -> Result<()> {
        let invalid = unissued(&endpoint.outsider);
        for (refused, key) in [
            (Refused::InvalidKey, invalid.as_str()),
            (Refused::NoModelAccess, endpoint.outsider.as_str()),
        ] {
            let status = client.status(key).await?;
            let receipts: Vec<Receipt> = self.provider.ask(&Command::Receipts).await?;
            ran.denials.push(Denial {
                refused,
                status,
                receipts: receipts.len(),
            });
        }
        Ok(())
    }

    /// Offers one mode to `client`, then waits for every answered call to
    /// be logged. Returns the run with no logs yet, and every record the
    /// gateway then held.
    ///
    /// # Errors
    ///
    /// Returns an error when an agent cannot observe, or its receipts or
    /// logs cannot be read.
    async fn load(&mut self, client: &Client, path: Path, mode: Mode) -> Result<(Run, Vec<Log>)> {
        let workload = self.workload.clone();
        let seconds = workload.measured_seconds;
        let (gateway, provider) = (&mut self.gateway, &mut self.provider);
        let mut observed = None;
        let Loaded {
            driven,
            calls,
            stopped,
        } = client
            .load(mode, &workload, async {
                let opened = (
                    Instant::now(),
                    wyrd_capacity::release_server::self_cpu_seconds(),
                );
                let watching = Command::Observe { seconds };
                let (stack, provider) = tokio::join!(
                    gateway.ask::<Observed>(&watching),
                    provider.ask::<Observed>(&watching)
                );
                let closed = wyrd_capacity::release_server::self_cpu_seconds();
                let driver = closed.zip(opened.1).map(|(closed, opened_at)| {
                    (closed - opened_at) / opened.0.elapsed().as_secs_f64()
                });
                observed = Some((stack, provider, driver));
            })
            .await;
        let (stack, provider, driver) = observed.ok_or("the window was never observed")?;
        let (stack, provider) = (stack?, provider?);
        let (logged_seconds, logs) = if path == Path::Control {
            (None, Vec::new())
        } else {
            let answered = calls
                .iter()
                .filter(|call| call.error.is_none())
                .map(|call| call.id)
                .collect();
            let command = Command::AwaitLogs {
                calls: answered,
                within: LOGS_GIVEN_UP_AFTER.saturating_sub(stopped.elapsed()),
            };
            timed_logs(stopped, self.gateway.ask(&command)).await?
        };
        let run = Run {
            mode,
            scheduled: driven.scheduled,
            missed: driven.missed,
            capped: driven.capped,
            peak_in_flight: driven.peak_in_flight,
            calls,
            receipts: self.provider.ask(&Command::Receipts).await?,
            logs: Vec::new(),
            logged_seconds,
            driver_cores: driver.ok_or("the driver's CPU is unreadable")?,
            provider_cores: provider.own_cores,
            stack_cores: stack.stack_cores,
            memory: stack.memory,
        };
        Ok((run, logs))
    }
}

/// Takes an agent's `answer` and the seconds from when the load `stopped`
/// until it was here, or `None` when some awaited call was never logged. One
/// reading of the driver's clock spans the command's delivery, the agent's
/// wait and its answer's return, so no delay between the hosts is lost.
///
/// # Errors
///
/// Returns an error when the agent cannot answer.
async fn timed_logs(
    stopped: tokio::time::Instant,
    answer: impl Future<Output = Result<Logged>>,
) -> Result<(Option<f64>, Vec<Log>)> {
    let Logged { complete, logs } = answer.await?;
    Ok((complete.then(|| stopped.elapsed().as_secs_f64()), logs))
}

/// A key no gateway issued: `key` with its last 16 characters replaced. Each
/// product issues its own key format, and one it cannot parse would be
/// refused as malformed.
fn unissued(key: &str) -> String {
    /// Characters replaced.
    const ENDING: usize = 16;
    let kept = key.chars().count().saturating_sub(ENDING);
    let ending = Uuid::new_v4().simple().to_string();
    key.chars()
        .take(kept)
        .chain(ending.chars().take(ENDING))
        .collect()
}

/// Checks that `ran` deployed exactly what the pilot `reference` did, for
/// the same questions on the same clock by this method, so no product is
/// tuned after its results were seen. Only the rate may differ: a retry
/// halves it.
///
/// # Errors
///
/// Returns an error when its version, images or configuration, the method or
/// anything else about the workload changed.
fn unchanged(reference: &Record, ran: &PathRecord, workload: &Workload) -> Result<()> {
    let piloted = reference.path(ran.path).map(|piloted| &piloted.product);
    let offered = Workload {
        rate: workload.rate,
        ..reference.workload.clone()
    };
    if reference.method != METHOD || piloted != Some(&ran.product) || offered != *workload {
        return Err("its method, deployment or workload changed since the pilot".into());
    }
    Ok(())
}

/// Files every record the gateway holds, `logs`, under `ran`'s runs, then
/// says whether its latest run has nothing wrong with it. Records of an
/// earlier run are filed again, so one duplicated since is still seen.
fn reconciled(ran: &mut PathRecord, logs: Vec<Log>, workload: &Workload) -> bool {
    file(logs, &mut ran.runs);
    ran.runs
        .last()
        .is_some_and(|run| run.faults(ran.path, workload).is_empty())
}

/// Gives each of a path's `runs` the `logs` of its own calls, replacing any
/// it had. A log of no scheduled call goes to both, so neither hides it.
fn file(logs: Vec<Log>, runs: &mut [Run]) {
    let sent: Vec<std::collections::HashSet<Uuid>> = runs
        .iter_mut()
        .map(|run| {
            run.logs.clear();
            run.calls.iter().map(|call| call.id).collect()
        })
        .collect();
    for log in logs {
        let owner = log
            .id
            .and_then(|id| sent.iter().position(|calls| calls.contains(&id)));
        for (index, run) in runs.iter_mut().enumerate() {
            if owner.is_none_or(|owner| owner == index) {
                run.logs.push(log.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests;
