//! The processes that run the gateway and the provider for the driver.
//!
//! Each is this same binary as `leaderboard agent`, started here
//! or over `ssh` on another host, taking one JSON [`Command`] a line on
//! stdin and answering each with one JSON line on stdout. A smoke and a
//! Linux run therefore differ only in where the agents start. An agent
//! whose driver goes away sees stdin close and removes its stack before it
//! exits, so an interrupted run leaves nothing behind.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::{HashSet, VecDeque};
use std::path::{Path as FilePath, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader, Lines,
};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_capacity::experiment::HostRecord;
use wyrd_capacity::release_server::{Host, self_cpu_seconds};

use crate::client::Endpoint;
use crate::corpus::Corpus;
use crate::memory::{self, Collector, Memory};
use crate::provider::Provider;
use crate::record::{LOGGED_WITHIN_SECONDS, Log, Machine, Product};
use crate::stack::{Stack, sha256_file};
use crate::{Path, Result};

/// Longest any one command may take: a gateway's first start migrates its
/// database.
const ANSWER_WITHIN: Duration = Duration::from_mins(8);

/// Longest an agent may take to remove its stack and exit once its driver
/// is done with it.
const EXIT_WITHIN: Duration = Duration::from_mins(2);

/// How long after load stops a gateway's records are still waited for. Past
/// [`LOGGED_WITHIN_SECONDS`] they are late; only waiting on tells a backlog
/// from records that were lost.
const LOGS_GIVEN_UP_SECONDS: f64 = 2.0 * LOGGED_WITHIN_SECONDS;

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
    /// Waits until the gateway has nothing left to write and each of `calls`
    /// is persisted; answers a [`Logged`].
    AwaitLogs {
        /// The request ids.
        calls: Vec<Uuid>,
        /// Seconds since the load was scheduled to stop.
        stopped_for: f64,
    },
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

/// What a gateway persisted.
#[derive(Debug, Serialize, Deserialize)]
pub struct Logged {
    /// Seconds from the scheduled end of sending until every awaited call
    /// was persisted, or `None` when some never were.
    pub seconds: Option<f64>,
    /// Every record it then held, of this load and any earlier one.
    pub logs: Vec<Log>,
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
    /// The deployed gateway, until its teardown was carried out.
    stack: Option<Stack>,
}

/// Answers commands from stdin until it closes, then removes any stack
/// still deployed, one being started or removed included.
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
    let input = BufReader::new(tokio::io::stdin());
    let served = agent.converse(input, tokio::io::stdout()).await;
    if let Some(stack) = &mut agent.stack {
        let left = stack.down().await;
        if !left.is_empty() {
            return Err(format!("the interrupted stack left {}", left.join(", ")).into());
        }
    }
    Ok(served?)
}

impl Agent {
    /// Answers each command line of `input` on `output`, in order, until
    /// `input` closes. Lines arriving during a command wait their turn;
    /// `input` closing during one means the driver is gone and abandons it.
    ///
    /// # Errors
    ///
    /// Returns an error when `input` or `output` fails.
    async fn converse(
        &mut self,
        input: impl AsyncBufRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
    ) -> std::io::Result<()> {
        let mut lines = input.lines();
        let mut queued = VecDeque::new();
        loop {
            let line = match queued.pop_front() {
                Some(line) => line,
                None => match lines.next_line().await? {
                    Some(line) => line,
                    None => return Ok(()),
                },
            };
            let answer = {
                let answering = self.answer(&line);
                tokio::pin!(answering);
                loop {
                    tokio::select! {
                        answer = &mut answering => break answer,
                        arrived = lines.next_line() => match arrived? {
                            Some(line) => queued.push_back(line),
                            None => return Ok(()),
                        },
                    }
                }
            };
            let answer = match answer {
                Ok(value) => json!({"ok": value}),
                Err(error) => json!({"error": error.to_string()}),
            };
            output.write_all(format!("{answer}\n").as_bytes()).await?;
            output.flush().await?;
        }
    }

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
            Command::AwaitLogs { calls, stopped_for } => {
                json!(self.await_logs(&calls, stopped_for).await?)
            }
            Command::Remove => {
                let left = match &mut self.stack {
                    Some(stack) => stack.down().await,
                    None => Vec::new(),
                };
                // Kept until now, so a teardown cut short is carried out
                // again as the agent exits.
                self.stack = None;
                json!(left)
            }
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

    /// Reads the persisted records until the gateway holds none back and each
    /// of `calls` is among them, or [`LOGS_GIVEN_UP_SECONDS`] passed since
    /// the load stopped, `stopped_for` seconds ago.
    ///
    /// # Errors
    ///
    /// Returns an error when the records cannot be read.
    async fn await_logs(&self, calls: &[Uuid], stopped_for: f64) -> Result<Logged> {
        let stack = self.stack()?;
        let asked = Instant::now();
        loop {
            // Read only after the drain, so the records hold all it wrote.
            let drained = stack.drained().await?;
            let logs = stack.logs().await?;
            let seconds = stopped_for + asked.elapsed().as_secs_f64();
            let held: HashSet<Uuid> = logs.iter().filter_map(|log| log.id).collect();
            let complete = drained && calls.iter().all(|call| held.contains(call));
            if complete || seconds > LOGS_GIVEN_UP_SECONDS {
                return Ok(Logged {
                    seconds: complete.then_some(seconds),
                    logs,
                });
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
                    .arg("agent")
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
                        "cd {} && exec {} agent",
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, duplex, split};

    use super::{Agent, Command};

    /// A command arriving while another is carried out waits its turn
    /// instead of ending it, and the driver going away ends one mid-way.
    ///
    /// # Panics
    ///
    /// Panics when a command is lost, or outlives its driver.
    #[tokio::test]
    async fn a_command_is_abandoned_only_when_its_driver_goes() {
        let (driver, agent) = duplex(4_096);
        let serving = tokio::spawn(async move {
            let (input, output) = split(agent);
            let mut agent = Agent {
                root: PathBuf::new(),
                provider: None,
                stack: None,
            };
            agent.converse(BufReader::new(input), output).await
        });
        let (answers, mut commands) = split(driver);
        let line = |command: &Command| format!("{}\n", serde_json::to_string(command).unwrap());
        let observe = line(&Command::Observe { seconds: 1 });
        let both = format!("{observe}{}", line(&Command::Receipts));
        commands.write_all(both.as_bytes()).await.unwrap();
        let mut answers = BufReader::new(answers).lines();
        let first = answers.next_line().await.unwrap().unwrap();
        assert!(first.contains("own_cores"), "{first}");
        let second = answers.next_line().await.unwrap().unwrap();
        assert!(second.contains("no provider is serving"), "{second}");

        let endless = line(&Command::Observe { seconds: 3_600 });
        commands.write_all(endless.as_bytes()).await.unwrap();
        commands.shutdown().await.unwrap();
        let left = tokio::time::timeout(std::time::Duration::from_secs(30), serving).await;
        assert!(left.unwrap().unwrap().is_ok());
        assert!(answers.next_line().await.unwrap().is_none());
    }
}
