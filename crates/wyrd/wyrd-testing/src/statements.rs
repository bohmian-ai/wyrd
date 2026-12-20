//! SQL statements a server handler executes, captured for statement-count
//! journeys.
//!
//! A journey installs [`StatementCapture`] as the process-global subscriber
//! before it starts the server, so the capture sees statements on the
//! server's runtime threads. Only statements emitted inside a span whose name
//! starts with one of the capture's handler prefixes are kept; authentication
//! middleware and background work run outside those spans.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

/// The process's one installed capture.
static INSTALLED: OnceLock<&'static StatementCapture> = OnceLock::new();

/// Global layer recording `(handler span, statement text)` in execution order
/// for every sqlx statement run inside a named handler span.
pub struct StatementCapture {
    /// Span-name prefixes whose statements are kept.
    handlers: &'static [&'static str],
    /// Dispatches inside the selected request spans, before stream consumption.
    submissions: AtomicUsize,
    /// Successful tenant-bound transaction acquisitions inside selected spans.
    tenant_bindings: AtomicUsize,
    /// Statements recorded since the last take.
    log: Mutex<Vec<(String, String)>>,
}

impl StatementCapture {
    /// The process's capture keeping statements inside spans named with one of
    /// `handlers`' prefixes, installing it on first use. A later call returns
    /// the first installation unchanged.
    ///
    /// # Panics
    /// Panics when another global subscriber is already installed.
    #[must_use]
    pub fn installed(handlers: &'static [&'static str]) -> &'static Self {
        INSTALLED.get_or_init(|| {
            let capture: &'static Self = Box::leak(Box::new(Self {
                handlers,
                submissions: AtomicUsize::new(0),
                tenant_bindings: AtomicUsize::new(0),
                log: Mutex::default(),
            }));
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture))
                .expect("install the handler statement capture");
            capture
        })
    }

    /// Drain Gate dispatches made under the same handler selection as SQLx.
    /// An abandoned response still counts once its query was submitted.
    #[must_use]
    pub fn take_submissions(&self) -> usize {
        self.submissions.swap(0, Ordering::Relaxed)
    }

    /// Drain successful tenant-bound transaction acquisitions (`set_config` +
    /// `BEGIN`) recorded under the same handler selection as SQLx.
    #[must_use]
    pub fn take_tenant_bindings(&self) -> usize {
        self.tenant_bindings.swap(0, Ordering::Relaxed)
    }

    /// Takes the statements recorded since the last call.
    ///
    /// # Panics
    /// Panics when the log lock was poisoned.
    pub fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.log.lock().expect("statement log lock"))
    }

    /// Takes the recorded statements and keeps those naming one of `tables`,
    /// dropping the tenant binding with `BEGIN`, the `COMMIT` or rollback, and
    /// any statement on another table.
    ///
    /// # Panics
    /// Panics when the log lock was poisoned.
    pub fn take_touching(&self, tables: &[&str]) -> Vec<(String, String)> {
        self.take()
            .into_iter()
            .filter(|(_, sql)| tables.iter().any(|table| sql.contains(table)))
            .collect()
    }
}

impl<S> tracing_subscriber::Layer<S> for &'static StatementCapture
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    /// Observe the dispatch span, before the first poll of the Oracle future.
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::Id,
        ctx: Context<'_, S>,
    ) {
        if attrs.metadata().name() == "bifrost.gate.query"
            && ctx.span_scope(id).is_some_and(|mut scope| {
                scope.any(|span| {
                    self.handlers
                        .iter()
                        .any(|prefix| span.name().starts_with(prefix))
                })
            })
        {
            self.submissions.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        /// The statement text of one sqlx event: the full SQL when sqlx
        /// abbreviated it, else its summary.
        #[derive(Default)]
        struct Statement {
            summary: String,
            full: String,
        }
        impl Visit for Statement {
            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "summary" => value.clone_into(&mut self.summary),
                    "db.statement" => value.clone_into(&mut self.full),
                    _ => {}
                }
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.record_str(field, format!("{value:?}").trim_matches('"'));
            }
        }
        if event.metadata().target() == "wyrd_sql::tenant_binding" {
            if ctx.event_scope(event).is_some_and(|mut scope| {
                scope.any(|span| {
                    self.handlers
                        .iter()
                        .any(|prefix| span.name().starts_with(prefix))
                })
            }) {
                self.tenant_bindings.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let Some(handler) = ctx.event_scope(event).and_then(|scope| {
            scope
                .map(|span| span.name())
                .find(|name| self.handlers.iter().any(|prefix| name.starts_with(prefix)))
        }) else {
            return;
        };
        let mut statement = Statement::default();
        event.record(&mut statement);
        let text = if statement.full.trim().is_empty() {
            statement.summary
        } else {
            statement.full
        };
        self.log
            .lock()
            .expect("statement log lock")
            .push((handler.to_owned(), text));
    }
}
