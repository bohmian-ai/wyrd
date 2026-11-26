//! Terminal-safe Oracle query command.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use arrow::json::WriterBuilder;
use arrow::json::writer::LineDelimited;
use clap::{ArgGroup, Args, ValueEnum};
use wyrd_client::bifrost::{BifrostClientError, QueryResultStream};
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_queue::variant::WyrdJsonEncoderFactory;
use wyrd_spec::vala::api::BifrostQueryRequest;

use crate::error::{CliBoundaryError, WyrdCliError};

/// Operator arguments for one streaming Oracle query.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("query_input")
        .required(true)
        .multiple(false)
        .args(["sql", "file"])
))]
pub struct QueryCommand {
    /// Wyrd server base URL. The credential is read from the ambient chain
    /// (`WYRD_ACCESS_TOKEN`, workload identity, `WYRD_API_KEY`, or
    /// `credentials.toml`), never from an argument.
    #[arg(long, env = "WYRD_SERVER_URL")]
    pub server: Option<String>,
    /// One SELECT statement, or one `EXPLAIN [ANALYZE]` of it.
    #[arg(long)]
    pub sql: Option<String>,
    /// Bounded UTF-8 file containing one SELECT, or one `EXPLAIN [ANALYZE]` of it.
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Row output encoding written to stdout.
    #[arg(long, value_enum, default_value_t = QueryOutputFormat::Jsonl)]
    pub format: QueryOutputFormat,
}

/// Supported stdout encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum QueryOutputFormat {
    /// Emit one JSON object per result row.
    Jsonl,
    /// Emit one valid Arrow IPC stream.
    Arrow,
}

/// Executes one query and writes data and diagnostics to their dedicated streams.
///
/// Rows stream to the unlocked, `Send` stdout handle as they arrive, so the
/// future stays `Send` for embedding runtimes; each write takes the stream's
/// lock only for its own duration.
///
/// # Errors
///
/// Returns a typed CLI error for missing configuration, input IO, client
/// construction, stream validation, Arrow encoding, or stdout failures.
pub async fn dispatch(command: QueryCommand) -> Result<std::process::ExitCode, CliBoundaryError> {
    execute(command, &mut io::stdout(), &mut io::stderr()).await?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// Runs the command against injectable output sinks for direct tests.
///
/// # Errors
///
/// Returns a typed CLI error under the same conditions as [`dispatch`].
pub async fn execute(
    command: QueryCommand,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> Result<(), CliBoundaryError> {
    let request = request(&command).map_err(CliBoundaryError::Local)?;
    let client = client(&command).map_err(CliBoundaryError::Local)?;
    let mut stream = Bifrost::query_only(&client)
        .query(&request)
        .await
        .map_err(CliBoundaryError::from)?;
    match command.format {
        QueryOutputFormat::Jsonl => write_jsonl(&mut stream, stdout).await?,
        QueryOutputFormat::Arrow => write_arrow(&mut stream, stdout).await?,
    }
    let terminal = stream
        .terminal()
        .ok_or_else(|| CliBoundaryError::from(BifrostClientError::IncompleteQueryStream))?;
    serde_json::to_writer(&mut *stderr, terminal)
        .map_err(output_error)
        .map_err(CliBoundaryError::Local)?;
    writeln!(stderr)
        .map_err(output_error)
        .map_err(CliBoundaryError::Local)?;
    Ok(())
}

/// Builds the pure wire request after reading the selected SQL source.
///
/// # Errors
///
/// Returns a CLI IO error when the selected file cannot be read as bounded
/// UTF-8, or a configuration error if clap invariants are bypassed in tests.
fn request(command: &QueryCommand) -> Result<BifrostQueryRequest, WyrdCliError> {
    const MAX_SQL_BYTES: u64 = 1024 * 1024;
    let sql = match (&command.sql, &command.file) {
        (Some(sql), None) => sql.clone(),
        (None, Some(path)) => {
            let metadata = fs::metadata(path).map_err(|source| WyrdCliError::Io { source })?;
            if metadata.len() > MAX_SQL_BYTES {
                return Err(WyrdCliError::Query {
                    detail: "SQL file exceeds 1 MiB".to_owned(),
                });
            }
            fs::read_to_string(path).map_err(|source| WyrdCliError::Io { source })?
        }
        _ => {
            return Err(WyrdCliError::QueryConfig {
                field: "--sql or --file",
            });
        }
    };
    Ok(BifrostQueryRequest {
        params: Vec::new(),
        sql,
        deadline_ms: None,
        profile: false,
        row_limit: None,
    })
}

/// Constructs the authenticated Wyrd client for one query invocation.
///
/// `--server` is required because a query names the deployment it reads; the
/// credential comes from the ambient chain like every other command. Assembly
/// itself belongs to [`crate::client`].
///
/// # Errors
///
/// Returns [`WyrdCliError::QueryConfig`] when `--server` is absent or blank,
/// and the client-assembly errors documented on
/// [`crate::client::from_global`].
fn client(command: &QueryCommand) -> Result<WyrdClient, WyrdCliError> {
    let server = command
        .server
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or(WyrdCliError::QueryConfig { field: "--server" })?;
    crate::client::from_global(Some(server))
}

/// Emits record batches as typed line-delimited JSON, Variants as JSON values.
///
/// # Errors
///
/// Returns a query error for stream or Arrow JSON failures, including broken
/// stdout pipes, and never reports truncated output as success.
async fn write_jsonl(
    stream: &mut QueryResultStream,
    stdout: &mut (dyn Write + Send),
) -> Result<(), CliBoundaryError> {
    let mut writer = WriterBuilder::new()
        .with_encoder_factory(Arc::new(WyrdJsonEncoderFactory))
        .build::<_, LineDelimited>(stdout);
    while let Some(batch) = stream.next_batch().await.map_err(CliBoundaryError::from)? {
        writer
            .write(&batch)
            .map_err(output_error)
            .map_err(CliBoundaryError::Local)?;
    }
    writer
        .finish()
        .map_err(output_error)
        .map_err(CliBoundaryError::Local)
}

/// Emits all batches as one valid Arrow IPC stream without terminal bytes.
///
/// # Errors
///
/// Returns a query error for stream, schema, Arrow IPC, or stdout failures.
async fn write_arrow(
    stream: &mut QueryResultStream,
    stdout: &mut (dyn Write + Send),
) -> Result<(), CliBoundaryError> {
    let first = stream.next_batch().await.map_err(CliBoundaryError::from)?;
    let schema = stream.schema().cloned().ok_or_else(|| {
        CliBoundaryError::Local(WyrdCliError::Query {
            detail: "query stream did not provide an Arrow schema".to_owned(),
        })
    })?;
    let mut writer = arrow::ipc::writer::StreamWriter::try_new(stdout, schema.as_ref())
        .map_err(output_error)
        .map_err(CliBoundaryError::Local)?;
    if let Some(batch) = first {
        writer
            .write(&batch)
            .map_err(output_error)
            .map_err(CliBoundaryError::Local)?;
    }
    while let Some(batch) = stream.next_batch().await.map_err(CliBoundaryError::from)? {
        writer
            .write(&batch)
            .map_err(output_error)
            .map_err(CliBoundaryError::Local)?;
    }
    writer
        .finish()
        .map_err(output_error)
        .map_err(CliBoundaryError::Local)
}

/// Maps boundary encoding and setup failures into a scrubbed CLI error.
fn output_error(error: impl std::fmt::Display) -> WyrdCliError {
    WyrdCliError::Query {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use clap::{Parser, Subcommand};

    use super::{QueryCommand, QueryOutputFormat, request};

    /// Minimal parser that exercises the public query command arguments.
    #[derive(Debug, Parser)]
    struct TestCli {
        /// Selected test command.
        #[command(subcommand)]
        command: TestCommand,
    }

    /// Test-only top-level command projection.
    #[derive(Debug, Subcommand)]
    enum TestCommand {
        /// Runs an Oracle query.
        Query(QueryCommand),
    }

    /// Proves exactly one SQL source is required.
    ///
    /// # Panics
    /// Panics when the parser accepts a query with no SQL source or with both
    /// `--sql` and `--file`.
    #[test]
    fn query_parser_rejects_missing_or_duplicate_sql_source() {
        assert!(TestCli::try_parse_from(["wyrd", "query", "--server", "x"]).is_err());
        assert!(
            TestCli::try_parse_from([
                "wyrd",
                "query",
                "--server",
                "x",
                "--sql",
                "SELECT 1",
                "--file",
                "query.sql",
            ])
            .is_err()
        );
    }

    /// Pins the operator-facing defaults.
    ///
    /// # Panics
    /// Panics when valid arguments fail to parse or the default output format
    /// differs.
    #[test]
    fn query_parser_uses_safe_defaults() {
        let cli = TestCli::try_parse_from(["wyrd", "query", "--server", "x", "--sql", "SELECT 1"])
            .expect("query arguments are valid");
        let TestCommand::Query(command) = cli.command;
        assert_eq!(command.format, QueryOutputFormat::Jsonl);
    }

    /// The CLI request projection carries only SQL and the optional deadline.
    ///
    /// # Panics
    /// Panics when the projection fails or serializes a source selector.
    #[test]
    fn query_request_has_no_source_selectors() {
        let command = QueryCommand {
            server: Some("http://localhost".to_owned()),
            sql: Some("SELECT 1".to_owned()),
            file: None,
            format: QueryOutputFormat::Jsonl,
        };
        let request = request(&command).expect("request projection succeeds");
        assert_eq!(
            serde_json::to_value(&request).expect("request serializes"),
            serde_json::json!({"sql": "SELECT 1", "deadline_ms": null})
        );
        assert!(
            TestCli::try_parse_from([
                "wyrd",
                "query",
                "--server",
                "x",
                "--sql",
                "SELECT 1",
                "--visibility",
                "fused",
            ])
            .is_err()
        );
    }
}
