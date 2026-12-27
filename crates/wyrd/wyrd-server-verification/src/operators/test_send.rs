//! Notification destination test sends.
//!
//! [`DestinationTester`] authorizes one test, admits it under the workspace's
//! [`TestSendLimit`], resolves the target and its credential, sends one fixed
//! synthetic message, and stages one `bifrost.system.destination_tests` row.
//! Every refusal happens before the provider is contacted and stages no row.
//! A test saves nothing, creates no binding, dispatch, or execution, and is
//! never sent again: a send that got no answer is reported `unknown`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::{DestinationTestsTable, DomainTable};
use chrono::Utc;
use tracing::Instrument as _;
use wyrd_server_auth::{Caller, audit};
use wyrd_server_foundation::registry_db_error;
use wyrd_server_outbox::{ScribeTable, ScribeWrite};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Action, Permission};
use wyrd_spec::card::operator::{NotifyChannel, OperatorAction};
use wyrd_spec::destination::{
    DeliveryFailureReason, DeliveryReason, DestinationTestOutcome, DestinationTestRequest,
    DestinationTestResult,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{DestinationId, DestinationTestId};
use wyrd_spec::operator_connection::{ConnectionSecret, OperatorConnectionStatus};
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_sql::queries::destinations::{StoredDestination, get_destination};
use wyrd_sql::queries::operator_connections::find_connection_views;

use super::{Attempt, CredentialOpener};
use crate::domain_state::VerificationState;

/// The whole message of every test send.
pub(super) const TEST_MESSAGE: &str = "[Wyrd test] This is a test notification from Wyrd. No verification ran and no action is needed.";

/// Audited operation name of one test send.
const TEST: &str = "destination.test";

/// Longest one test waits for the provider; well inside the HTTP edge timeout,
/// so the caller hears `unknown` rather than a gateway timeout.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Tests one workspace may send in one [`WINDOW`].
const TESTS_PER_WINDOW: u32 = 10;

/// Length of a workspace's fixed test window.
const WINDOW: Duration = Duration::from_mins(1);

/// The one schema every staged test row shares: the table's fields, then the
/// workload, subject, and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = DestinationTestsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// Fixed-window count of each workspace's test sends in this process.
// ponytail: per process, so N replicas allow N times the limit; count in a
// shared store if a deployment needs one exact ceiling.
#[derive(Debug, Default)]
pub struct TestSendLimit {
    /// Each workspace's window start and the tests admitted in it.
    windows: Mutex<HashMap<DataTenantId, (Instant, u32)>>,
}

impl TestSendLimit {
    /// End every workspace's window, so a test can record more sends than one
    /// window admits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn end_windows(&self) {
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Admit one test of `tenant` at `now`, dropping every ended window.
    ///
    /// # Errors
    /// Returns [`WyrdError::DestinationTestAttempts`] with
    /// `retry_after_seconds` once the workspace's window is full.
    fn admit(&self, tenant: DataTenantId, now: Instant) -> Result<(), WyrdError> {
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        windows.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        let (start, sent) = windows.entry(tenant).or_insert((now, 0));
        if *sent < TESTS_PER_WINDOW {
            *sent += 1;
            return Ok(());
        }
        let wait = WINDOW.saturating_sub(now.duration_since(*start));
        Err(WyrdError::DestinationTestAttempts {
            message: format!(
                "a workspace may send {TESTS_PER_WINDOW} notification tests per minute"
            ),
            details: serde_json::json!({ "retry_after_seconds": wait.as_secs() + 1 }),
        })
    }
}

/// One authorized test: where it goes and what it is recorded as.
struct TestSend {
    /// Identity of the test and its record.
    test_id: DestinationTestId,
    /// The saved destination it names, when there is one.
    destination_id: Option<DestinationId>,
    /// Whether `channel` is unsaved.
    draft: bool,
    /// The target sent to.
    channel: NotifyChannel,
}

impl TestSend {
    /// This test's `bifrost.system.destination_tests` row.
    ///
    /// # Errors
    /// Returns an internal error when a value does not fit its column.
    fn row(&self, result: &DestinationTestResult) -> Result<StagedRow, WyrdError> {
        let (provider, connection) = self.channel.connection();
        let routing = match &self.channel {
            NotifyChannel::Slack { channel_id, .. } => channel_id,
            NotifyChannel::PagerDuty { route, .. } => route,
        };
        let cells = SCHEMA
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "test_id" => Cell::text(Some(self.test_id.to_string())),
                "destination_id" => Cell::text(self.destination_id.map(|id| id.to_string())),
                "draft" => Cell::Flag(self.draft),
                "provider" => Cell::text(Some(<&str>::from(provider))),
                "connection" => Cell::text(Some(connection.as_str())),
                "routing" => Cell::text(Some(routing.as_str())),
                "outcome" => Cell::text(Some(<&str>::from(result.outcome))),
                "reason" => Cell::text(result.reason.as_ref().map(DeliveryReason::as_str)),
                "tested_at" => Cell::Micros(Some(result.tested_at.timestamp_micros())),
                // Shared dimensions and the workload, subject, and run columns.
                _ => Cell::text(None::<&str>),
            })
            .collect();
        StagedRow::new(Arc::clone(&SCHEMA), cells)
            .map_err(|error| WyrdError::internal(format!("destination test row: {error}")))
    }
}

/// Owner of notification test sends for one request.
pub struct DestinationTester<'a> {
    /// Process state: destinations, connections, delivery, and the outbox.
    state: &'a VerificationState,
}

impl<'a> DestinationTester<'a> {
    /// Build the tester over this process's state.
    #[must_use]
    pub const fn new(state: &'a VerificationState) -> Self {
        Self { state }
    }

    /// Send one synthetic message to a saved or draft target.
    ///
    /// The send and its record run in their own task, so a caller who
    /// disconnects neither cancels a message already on its way nor loses its
    /// record. Recording is not awaited.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the grants the
    /// target needs, [`WyrdError::SpecInvalidOperator`] for an invalid draft,
    /// [`WyrdError::DestinationNotFound`],
    /// [`WyrdError::DestinationConflict`] when the saved destination is not at
    /// the confirmed revision, [`WyrdError::SpecDestinationUnavailable`] when
    /// it is disabled, [`WyrdError::SpecOperatorConnectionUnavailable`] when
    /// the connection is missing or disabled,
    /// [`WyrdError::DestinationTestAttempts`] past the workspace's limit,
    /// [`WyrdError::OperatorKeyUnavailable`] when the credential cannot be
    /// opened, or a registry error. Nothing was sent in any of these cases.
    /// Returns an internal error when the send task fails.
    pub async fn send(
        &self,
        caller: &Caller,
        request: DestinationTestRequest,
    ) -> Result<DestinationTestResult, WyrdError> {
        let test = match request {
            DestinationTestRequest::Saved {
                destination_id,
                revision,
            } => self.saved(caller, destination_id, revision).await?,
            DestinationTestRequest::Draft {
                destination_id,
                channel,
            } => self.draft(caller, destination_id, channel).await?,
        };
        self.state
            .verification
            .test_sends()
            .admit(caller.data_tenant_id, Instant::now())?;
        let secret = self
            .credential(caller.data_tenant_id, &test.channel)
            .await?;

        let (state, tenant, attribution) = (
            self.state.clone(),
            caller.data_tenant_id,
            caller.attribution(),
        );
        let sent = async move {
            let attempt = tokio::time::timeout(
                TEST_TIMEOUT,
                state.verification.delivery().send_test(
                    &test.channel,
                    &secret,
                    test.test_id,
                    TEST_TIMEOUT,
                ),
            )
            .await;
            let (outcome, reason) = attempt.map_or_else(
                |_| {
                    (
                        DestinationTestOutcome::Unknown,
                        Some(DeliveryFailureReason::AttemptTimedOut),
                    )
                },
                outcome,
            );
            let result = DestinationTestResult {
                test_id: test.test_id,
                provider: test.channel.connection().0,
                outcome,
                reason: reason.map(DeliveryReason::Known),
                tested_at: Utc::now(),
            };
            match test.row(&result) {
                Ok(row) => {
                    state.bifrost.scribe_outbox().stage(
                        tenant,
                        ScribeWrite::Fenced {
                            table: ScribeTable::DestinationTests,
                            batch: test.test_id.as_uuid(),
                            row,
                            attribution,
                            activity: None,
                            acked: Mutex::new(None),
                        },
                    );
                }
                Err(error) => {
                    tracing::error!(test_id = %test.test_id, %error, "a notification test was not recorded");
                }
            }
            result
        };
        tokio::spawn(sent.in_current_span())
            .await
            .map_err(|error| WyrdError::internal(format!("notification test task: {error}")))
    }

    /// Authorize and resolve an unchanged saved target with invoke alone.
    ///
    /// # Errors
    /// Returns the authorization, not-found, revision, and disabled refusals
    /// named on [`Self::send`].
    async fn saved(
        &self,
        caller: &Caller,
        destination_id: DestinationId,
        revision: Option<i64>,
    ) -> Result<TestSend, WyrdError> {
        self.authorize(
            caller,
            &Permission::destination(destination_id, Action::Invoke),
            &format!("destination:{destination_id}"),
        )?;
        let stored = self.active(caller.data_tenant_id, destination_id).await?;
        if revision.is_some_and(|confirmed| confirmed != stored.revision) {
            return Err(WyrdError::DestinationConflict {
                message: "the notification destination changed after its target was confirmed"
                    .to_owned(),
                details: serde_json::json!({ "destination_id": destination_id }),
            });
        }
        Ok(TestSend {
            test_id: DestinationTestId::new_v7(),
            destination_id: Some(destination_id),
            draft: false,
            channel: stored.channel,
        })
    }

    /// Authorize and resolve an unsaved target: workspace write and invoke,
    /// then use of the connection it selects.
    ///
    /// A connection the workspace does not have needs the workspace-wide
    /// grant, so its absence is reported only to a caller who may use every
    /// connection.
    ///
    /// # Errors
    /// Returns the validation, authorization, not-found, and disabled refusals
    /// named on [`Self::send`].
    async fn draft(
        &self,
        caller: &Caller,
        destination_id: Option<DestinationId>,
        channel: NotifyChannel,
    ) -> Result<TestSend, WyrdError> {
        channel.validate("channel", None, None)?;
        self.authorize(caller, &Permission::destinations_write(), "destinations")?;
        self.authorize(caller, &Permission::destinations_invoke(), "destinations")?;
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let found = find_connection_views(&mut conn, [channel.connection()])
            .await
            .map_err(registry_db_error)?
            .pop();
        conn.commit().await.map_err(registry_db_error)?;
        let (required, resource) = found.map_or_else(
            || (Permission::connections_use(), "connections".to_owned()),
            |view| {
                (
                    Permission::connection(view.connection_id, Action::Use),
                    format!("connection:{}", view.connection_id),
                )
            },
        );
        self.authorize(caller, &required, &resource)?;
        if let Some(edited) = destination_id {
            self.active(caller.data_tenant_id, edited).await?;
        }
        Ok(TestSend {
            test_id: DestinationTestId::new_v7(),
            destination_id,
            draft: true,
            channel,
        })
    }

    /// Read one destination that may be sent to.
    ///
    /// # Errors
    /// Returns [`WyrdError::DestinationNotFound`],
    /// [`WyrdError::SpecDestinationUnavailable`] when it is disabled, or a
    /// registry error.
    async fn active(
        &self,
        tenant: DataTenantId,
        destination_id: DestinationId,
    ) -> Result<StoredDestination, WyrdError> {
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let stored = get_destination(&mut conn, destination_id)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let details = serde_json::json!({ "destination_id": destination_id });
        match stored {
            None => Err(WyrdError::DestinationNotFound {
                message: "no notification destination with this ID in the caller's workspace"
                    .to_owned(),
                details,
            }),
            Some(stored) if stored.status != OperatorConnectionStatus::Active => {
                Err(WyrdError::SpecDestinationUnavailable {
                    message: "the notification destination is disabled".to_owned(),
                    details,
                })
            }
            Some(stored) => Ok(stored),
        }
    }

    /// Open the active connection credential `channel` sends with.
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecOperatorConnectionUnavailable`] when the
    /// connection is missing or disabled, and
    /// [`WyrdError::OperatorKeyUnavailable`] when its credential cannot be
    /// read or opened.
    async fn credential(
        &self,
        tenant: DataTenantId,
        channel: &NotifyChannel,
    ) -> Result<ConnectionSecret, WyrdError> {
        let action = OperatorAction::Notify {
            channel: channel.clone(),
        };
        let opener = CredentialOpener {
            postgres: self.state.postgres.wyrd(),
            secrets: &self.state.operator_secrets,
        };
        let (provider, connection) = channel.connection();
        let details = serde_json::json!({ "provider": provider, "connection": connection });
        match opener.open(tenant, &action).await {
            Ok(Some((secret, _))) => Ok(secret),
            Err(Attempt::Terminal(error))
                if error.reason == DeliveryFailureReason::ConnectionUnavailable =>
            {
                Err(WyrdError::SpecOperatorConnectionUnavailable {
                    message: error.message,
                    details,
                })
            }
            Ok(None) | Err(_) => Err(WyrdError::OperatorKeyUnavailable {
                message: "the connection credential cannot be opened".to_owned(),
                details,
            }),
        }
    }

    /// Evaluate `required` and stage the decision on the process outbox.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when the caller lacks it.
    fn authorize(
        &self,
        caller: &Caller,
        required: &Permission,
        resource: &str,
    ) -> Result<(), WyrdError> {
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            required,
            TEST,
            resource,
        )
    }
}

/// What `attempt` proves about a test, with the stable reason when it did not
/// succeed. A send that got no answer is `unknown`, never `failed`.
fn outcome(attempt: Attempt) -> (DestinationTestOutcome, Option<DeliveryFailureReason>) {
    match attempt {
        Attempt::Delivered => (DestinationTestOutcome::Accepted, None),
        Attempt::Terminal(error) | Attempt::Retry { error, .. } => {
            let unanswered = [
                DeliveryFailureReason::AttemptTimedOut,
                DeliveryFailureReason::DestinationUnreachable,
            ]
            .contains(&error.reason);
            let outcome = if unanswered {
                DestinationTestOutcome::Unknown
            } else {
                DestinationTestOutcome::Failed
            };
            (outcome, Some(error.reason))
        }
        Attempt::Release => (DestinationTestOutcome::Unknown, None),
    }
}

#[cfg(test)]
mod tests {
    //! The process test window and the screened, single test send.

    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_auth_oidc::{AddressPolicy, ScreenedHttp};
    use wyrd_spec::auth::SecretBearer;

    use super::super::{OperatorDelivery, ProviderEndpoints};
    use super::*;

    /// A full window refuses only its own workspace, says when it ends, and
    /// admits again once it has.
    #[test]
    fn a_full_window_refuses_one_workspace_until_it_ends() {
        let limit = TestSendLimit::default();
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let start = Instant::now();
        for _ in 0..TESTS_PER_WINDOW {
            limit.admit(tenant, start).expect("inside the limit");
        }
        let refused = limit.admit(tenant, start + Duration::from_secs(20));
        let Err(WyrdError::DestinationTestAttempts { details, .. }) = refused else {
            panic!("the full window admits: {refused:?}");
        };
        assert_eq!(details["retry_after_seconds"], 41);
        limit.admit(other, start).expect("another workspace sends");
        limit
            .admit(tenant, start + WINDOW)
            .expect("the next window sends");
    }

    /// Under the production address policy a provider that resolves to an
    /// internal address fails the test without receiving a request.
    #[tokio::test]
    async fn a_disallowed_origin_receives_no_request() {
        let mock = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(202))
            .mount(&mock)
            .await;
        let url: url::Url = mock.uri().parse().expect("mock URL");
        let send = async |policy| {
            let delivery = OperatorDelivery::new(
                ScreenedHttp::new(policy),
                ProviderEndpoints {
                    slack: url.clone(),
                    pager_duty: url.clone(),
                },
            );
            let channel = serde_json::from_value(serde_json::json!({
                "kind": "pager_duty", "connection": "ops-pagerduty", "route": "ops",
                "severity": "critical", "summary": "s"
            }))
            .expect("channel");
            let secret = ConnectionSecret::Token {
                value: SecretBearer::new("key".to_owned()),
            };
            outcome(
                delivery
                    .send_test(&channel, &secret, DestinationTestId::new_v7(), TEST_TIMEOUT)
                    .await,
            )
        };
        assert_eq!(
            send(AddressPolicy::BlockInternal).await,
            (
                DestinationTestOutcome::Failed,
                Some(DeliveryFailureReason::DestinationRejected)
            )
        );
        assert_eq!(mock.received_requests().await.expect("recorded").len(), 0);
        assert_eq!(
            send(AddressPolicy::AllowInternal).await,
            (DestinationTestOutcome::Accepted, None)
        );
        assert_eq!(mock.received_requests().await.expect("recorded").len(), 1);
    }
}
