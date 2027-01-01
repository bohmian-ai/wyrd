//! The processes that run the gateway and the provider for the driver.
//!
//! Each is this same binary as `capacity leaderboard agent`, started here
//! or over `ssh` on another host, taking one JSON [`Command`] a line on
//! stdin and answering each with one JSON line on stdout. A smoke and a
//! Linux run therefore differ only in where the agents start. An agent
//! whose driver goes away sees stdin close and removes its stack before it
//! exits, so an interrupted run leaves nothing behind.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::path::{Path as FilePath, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_capacity::experiment::HostRecord;
use wyrd_capacity::release_server::{Host, self_cpu_seconds};

use crate::leaderboard::client::Endpoint;
use crate::leaderboard::corpus::Corpus;
use crate::leaderboard::memory::{self, Collector, Memory};
use crate::leaderboard::provider::Provider;
use crate::leaderboard::record::{LOGGED_WITHIN_SECONDS, Log, Machine, Product};
use crate::leaderboard::stack::{Stack, sha256_file};
use crate::leaderboard::{Path, Result};

/// Longest any one command may take: a gateway's first start migrates its
/// database.
const ANSWER_WITHIN: Duration = Duration::from_mins(8);

/// Longest an agent may take to remove its stack and exit once its driver
/// is done with it.
const EXIT_WITHIN: Duration = Duration::from_mins(2);

/// Pause between two reads of a gateway's persisted records.
const LOG_POLL: Duration = Duration::from_millis(500);

/// One thing a driver asks of an agent.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// Names its host and binary; answers a [`Machine`].
    Identify,
    /// Serves the provider on `bind` to callers with `credential`; answers
    /// its port.
    Serve {
        /// Address to listen on.
        bind: String,
        /// The credential a gateway must present.
        credential: String,
    },
    /// Forgets earlier receipts and watches for the callers' `secrets`.
    Watch {
        /// Keys that must never arrive.
        secrets: Vec<String>,
    },
    /// Takes the receipts since the last take.
    Receipts,
    /// Deploys a gateway; answers a [`Deployed`].
    Deploy {
        /// Which one.
        path: Path,
        /// The provider, as a container on the gateway host reaches it, and
        /// as a process there does.
        provider_urls: [String; 2],
        /// The credential it takes.
        credential: String,
    },
    /// Watches CPU and memory for a window; answers an [`Observed`].
    Observe {
        /// Its length.
        seconds: u64,
    },
    /// Waits until each of `calls` is persisted; answers the seconds that
    /// took, or null when they were not within the allowed time.
    AwaitLogs {
        /// The request ids.
        calls: Vec<Uuid>,
    },
    /// Every persisted record.
    Logs,
    /// Removes the gateway; answers what is left behind.
    Remove,
    /// Proves the memory collector on this host; answers the increases it
    /// measured.
    CheckMemory,
}

/// A deployed gateway.
#[derive(Debug, Serialize, Deserialize)]
pub struct Deployed {
    /// Where to call it.
    pub endpoint: Endpoint,
    /// What it is.
    pub product: Product,
}

/// What one host saw over a window.
#[derive(Debug, Serialize, Deserialize)]
pub struct Observed {
    /// Mean cores the agent itself used.
    pub own_cores: f64,
    /// Mean cores the deployed stack used, when there is one.
    pub stack_cores: Option<f64>,
    /// The stack's memory.
    pub memory: Memory,
}

/// This machine and binary.
///
/// # Errors
///
/// Returns an error when the host or binary cannot be read.
pub fn identify() -> Result<Machine> {
    Ok(Machine {
        name: sysinfo::System::host_name().unwrap_or_else(|| "unknown".to_owned()),
        host: HostRecord::new(&Host::detect()?, "Docker volumes and local files"),
        binary_sha256: sha256_file(&std::env::current_exe()?)?,
    })
}

/// What an agent holds between commands.
struct Agent {
    /// The repository root.
    root: PathBuf,
    /// The provider, once asked to serve.
    provider: Option<Provider>,
    /// The deployed gateway.
    stack: Option<Stack>,
}

/// Answers commands from stdin until it closes, then removes any stack
/// still deployed.
///
/// # Errors
///
/// Returns an error when stdin or stdout fails, or removal leaves
/// something behind.
pub async fn serve(root: &FilePath) -> Result<()> {
    let mut agent = Agent {
        root: root.to_path_buf(),
        provider: None,
        stack: None,
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let served = loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        let answer = tokio::select! {
            answered = agent.answer(&line) => match answered {
                Ok(value) => json!({"ok": value}),
                Err(error) => json!({"error": error.to_string()}),
            },
            // Stdin closing mid-command means the driver is gone.
            _ = lines.next_line() => break Ok(()),
        };
        if let Err(error) = stdout.write_all(format!("{answer}\n").as_bytes()).await {
            break Err(error);
        }
        if let Err(error) = stdout.flush().await {
            break Err(error);
        }
    };
    if let Some(stack) = agent.stack.take() {
        let left = stack.down().await;
        if !left.is_empty() {
            return Err(format!("the interrupted stack left {}", left.join(", ")).into());
        }
    }
    Ok(served?)
}

impl Agent {
    /// Carries out the command `line` holds.
    ///
    /// # Errors
    ///
    /// Returns the command's failure, or that it is unreadable or out of
    /// order.
    async fn answer(&mut self, line: &str) -> Result<Value> {
        let value = match serde_json::from_str(line)? {
            Command::Identify => json!(identify()?),
            Command::Serve { bind, credential } => {
                let corpus = Arc::new(Corpus::new());
                let provider = Provider::serve(corpus, &bind, &credential).await?;
                let port = provider.address().port();
                self.provider = Some(provider);
                json!(port)
            }
            Command::Watch { secrets } => {
                self.provider()?.watch(secrets);
                Value::Null
            }
            Command::Receipts => json!(self.provider()?.receipts()),
            Command::Deploy {
                path,
                provider_urls: [contained, native],
                credential,
            } => {
                let url = if path == Path::Wyrd {
                    native
                } else {
                    contained
                };
                let prepared = Stack::prepare(&self.root, path, &url, &credential).await?;
                // Kept before it starts, so a failed or cancelled start is
                // still removed.
                let stack = self.stack.insert(prepared);
                let endpoint = stack.up().await?;
                let product = stack.product().await?;
                json!(Deployed { endpoint, product })
            }
            Command::Observe { seconds } => json!(self.observe(seconds).await?),
            Command::AwaitLogs { calls } => json!(self.await_logs(&calls).await?),
            Command::Logs => json!(self.stack()?.logs().await?),
            Command::Remove => match self.stack.take() {
                Some(stack) => json!(stack.down().await),
                None => json!([]),
            },
            Command::CheckMemory => {
                let checked = tokio::task::spawn_blocking(|| {
                    memory::check().map_err(|error| error.to_string())
                });
                json!(checked.await??)
            }
        };
        Ok(value)
    }

    /// The serving provider.
    ///
    /// # Errors
    ///
    /// Returns an error before [`Command::Serve`].
    fn provider(&self) -> Result<&Provider> {
        Ok(self.provider.as_ref().ok_or("no provider is serving")?)
    }

    /// The deployed stack.
    ///
    /// # Errors
    ///
    /// Returns an error when none is deployed.
    fn stack(&self) -> Result<&Stack> {
        Ok(self.stack.as_ref().ok_or("no gateway is deployed")?)
    }

    /// The CPU and memory used over the next `seconds`.
    ///
    /// # Errors
    ///
    /// Returns an error when a CPU reading fails.
    async fn observe(&self, seconds: u64) -> Result<Observed> {
        let window = Duration::from_secs(seconds);
        let end = Instant::now() + window;
        let memory = match &self.stack {
            None => None,
            Some(stack) => {
                let collector = Collector::new(PathBuf::from("/proc"), stack.processes().await?);
                Some(tokio::task::spawn_blocking(move || {
                    collector.observe(end.saturating_duration_since(Instant::now()))
                }))
            }
        };
        let opened = self.cpu().await?;
        tokio::time::sleep_until(end).await;
        let closed = self.cpu().await?;
        let elapsed = (closed.at - opened.at).as_secs_f64();
        Ok(Observed {
            own_cores: (closed.own - opened.own) / elapsed,
            stack_cores: closed
                .stack
                .zip(opened.stack)
                .map(|(closed, opened)| (closed - opened) / elapsed),
            memory: match memory {
                Some(sampling) => sampling.await?,
                None => Memory::Unavailable("nothing is deployed".to_owned()),
            },
        })
    }

    /// Cumulative CPU seconds now.
    ///
    /// # Errors
    ///
    /// Returns an error when a process or service cannot be read.
    async fn cpu(&self) -> Result<Cpu> {
        let stack = match &self.stack {
            Some(stack) => Some(stack.cpu_usec().await? as f64 / 1e6),
            None => None,
        };
        Ok(Cpu {
            at: Instant::now(),
            own: self_cpu_seconds().ok_or("this process's CPU is unreadable")?,
            stack,
        })
    }

    /// Reads the persisted records until each of `calls` is among them, and
    /// returns how long that took.
    ///
    /// # Errors
    ///
    /// Returns an error when the records cannot be read.
    async fn await_logs(&self, calls: &[Uuid]) -> Result<Option<f64>> {
        let stack = self.stack()?;
        let started = Instant::now();
        loop {
            let logs: std::collections::HashSet<Uuid> = stack
                .logs()
                .await?
                .into_iter()
                .filter_map(|log: Log| log.id)
                .collect();
            let elapsed = started.elapsed().as_secs_f64();
            if elapsed > LOGGED_WITHIN_SECONDS {
                return Ok(None);
            }
            if calls.iter().all(|call| logs.contains(call)) {
                return Ok(Some(elapsed));
            }
            tokio::time::sleep(LOG_POLL).await;
        }
    }
}

/// One reading of cumulative CPU seconds.
struct Cpu {
    /// When it was taken.
    at: Instant,
    /// The agent's own.
    own: f64,
    /// The deployed stack's.
    stack: Option<f64>,
}

/// The driver's end of one agent.
pub struct Peer {
    /// The agent, or the `ssh` carrying it.
    child: Child,
    /// Where commands go.
    input: ChildStdin,
    /// Where answers come from.
    answers: Lines<BufReader<ChildStdout>>,
}

impl Peer {
    /// Starts an agent on `host`, or on this machine when `None`. A remote
    /// host needs this checkout and its built binaries at the same paths.
    ///
    /// # Errors
    ///
    /// Returns an error when the process cannot start.
    pub fn start(root: &FilePath, host: Option<&str>) -> Result<Self> {
        let binary = std::env::current_exe()?;
        let mut command = match host {
            None => {
                let mut command = tokio::process::Command::new(&binary);
                command
                    .args(["leaderboard", "agent"])
                    .current_dir(root)
                    // Ctrl-C reaches only the driver, which then lets the
                    // agent clean up.
                    .process_group(0);
                command
            }
            Some(host) => {
                let mut command = tokio::process::Command::new("ssh");
                command
                    .args(["-T", "-o", "BatchMode=yes", "--", host])
                    .arg(format!(
                        "cd {} && exec {} leaderboard agent",
                        quoted(&root.canonicalize()?),
                        quoted(&binary)
                    ))
                    .process_group(0);
                command
            }
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().ok_or("the agent has no stdin")?;
        let output = child.stdout.take().ok_or("the agent has no stdout")?;
        Ok(Self {
            child,
            input,
            answers: BufReader::new(output).lines(),
        })
    }

    /// Carries out `command` on the agent and returns its answer.
    ///
    /// # Errors
    ///
    /// Returns the agent's own failure, or that it stopped, answered
    /// something else, or took longer than [`ANSWER_WITHIN`].
    pub async fn ask<T: DeserializeOwned>(&mut self, command: &Command) -> Result<T> {
        let line = serde_json::to_string(command)?;
        self.input.write_all(format!("{line}\n").as_bytes()).await?;
        self.input.flush().await?;
        let mut answer: Value = tokio::time::timeout(ANSWER_WITHIN, self.answers.next_line())
            .await
            .map_err(|_| "an agent did not answer in time")??
            .ok_or("an agent stopped")
            .and_then(|line| {
                serde_json::from_str(&line).map_err(|_| "an agent's answer is not JSON")
            })?;
        if let Some(error) = answer["error"].as_str() {
            return Err(error.into());
        }
        Ok(serde_json::from_value(answer["ok"].take())?)
    }

    /// Lets the agent go and waits until it has cleaned up and exited.
    ///
    /// # Errors
    ///
    /// Returns an error when it fails to, or takes longer than
    /// [`EXIT_WITHIN`].
    pub async fn close(mut self) -> Result<()> {
        drop(self.input);
        let status = tokio::time::timeout(EXIT_WITHIN, self.child.wait())
            .await
            .map_err(|_| "an agent did not exit in time")??;
        if !status.success() {
            return Err(format!("an agent failed to clean up: {status}").into());
        }
        Ok(())
    }
}

/// `path` as one word of a POSIX shell command.
fn quoted(path: &FilePath) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}
