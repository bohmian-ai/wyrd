//! Test-only HTTP request gate for holding authenticated requests at the real
//! Rust server boundary and observing release, completion, or client
//! cancellation.
//!
//! Never mounted by production `build_router`: only [`crate::WyrdTestServerBuilder`]
//! wraps the test server router when a journey explicitly installs one.

use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::WyrdTestServerError;

/// Active matching rule for holding inbound requests.
#[derive(Clone, Debug)]
struct ArmRule {
    /// Substring the request URI path must contain.
    path_contains: String,
    /// Optional exact HTTP method (uppercased).
    method: Option<String>,
}

/// Mutable counters protected by a short synchronous mutex.
#[derive(Default)]
struct GateState {
    /// Monotonic generation bumped on every `arm` and `reset` so guards from
    /// prior cycles cannot corrupt newly reset counters.
    generation: u64,
    /// Currently armed matching rule, or `None` when disarmed.
    rule: Option<ArmRule>,
    /// Requests currently waiting at the gate or executing downstream.
    in_flight: u64,
    /// Total matched requests that arrived since the last arm/reset.
    arrived_count: u64,
    /// Matched requests whose handler future was dropped before completion.
    cancelled_count: u64,
    /// Matched requests that completed and produced a response.
    completed_count: u64,
}

/// JSON snapshot served by `GET /status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateStatus {
    /// Whether new matching requests will be held.
    pub armed: bool,
    /// Matched requests currently held or executing.
    pub in_flight: u64,
    /// Matched requests observed since the last arm or reset.
    pub arrived_count: u64,
    /// Matched requests dropped/cancelled before returning a response.
    pub cancelled_count: u64,
    /// Matched requests that completed normally.
    pub completed_count: u64,
}

/// Request body accepted by `POST /arm`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArmRequest {
    /// Substring matched against `request.uri().path()`.
    path_contains: String,
    /// Optional HTTP method filter (case-insensitive).
    method: Option<String>,
}

/// Shared request-delay and cancellation observer installed in front of a test
/// server's composed router.
#[derive(Default)]
pub struct RequestGate {
    /// Synchronized arm rule and counters.
    state: Mutex<GateState>,
    /// Wakes every request held by the current arm rule on release/reset.
    notify: Notify,
}

/// Tracks one held request so client-initiated aborts increment `cancelled_count`.
struct HeldGuard {
    /// Owning gate.
    gate: Arc<RequestGate>,
    /// Arm/reset generation captured when this request entered the gate.
    generation: u64,
    /// Whether the downstream handler returned a response.
    completed: bool,
}

impl Drop for HeldGuard {
    /// Decrements `in_flight` and records completion or cancellation when this
    /// guard still belongs to the active generation.
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.generation != self.generation {
            return;
        }
        state.in_flight = state.in_flight.saturating_sub(1);
        if self.completed {
            state.completed_count += 1;
        } else {
            state.cancelled_count += 1;
        }
    }
}

impl RequestGate {
    /// Create a new disarmed request gate.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Reset counters and hold subsequent requests matching `path_contains` and
    /// optional `method`.
    pub fn arm(&self, path_contains: String, method: Option<String>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_generation = state.generation.wrapping_add(1);
        *state = GateState {
            generation: next_generation,
            rule: Some(ArmRule {
                path_contains,
                method: method.map(|value| value.to_ascii_uppercase()),
            }),
            ..GateState::default()
        };
    }

    /// Disarm the gate and release every currently held request.
    pub fn release(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.rule = None;
        }
        self.notify.notify_waiters();
    }

    /// Disarm, release every held request, and reset all counters to zero.
    pub fn reset(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next_generation = state.generation.wrapping_add(1);
            *state = GateState {
                generation: next_generation,
                ..GateState::default()
            };
        }
        self.notify.notify_waiters();
    }

    /// Return the current gate state and counters.
    #[must_use]
    pub fn status(&self) -> GateStatus {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        GateStatus {
            armed: state.rule.is_some(),
            in_flight: state.in_flight,
            arrived_count: state.arrived_count,
            cancelled_count: state.cancelled_count,
            completed_count: state.completed_count,
        }
    }

    /// Axum middleware that holds matching requests until released.
    ///
    /// Registers the `Notify` waiter before re-checking `rule` so a concurrent
    /// [`Self::release`] cannot lose a wakeup. Dropping the request future
    /// while waiting or executing increments `cancelled_count` for the active
    /// generation.
    pub async fn middleware(self: Arc<Self>, request: Request, next: Next) -> Response {
        let matched = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let matches = state.rule.as_ref().is_some_and(|rule| {
                request.uri().path().contains(&rule.path_contains)
                    && rule
                        .method
                        .as_deref()
                        .is_none_or(|method| request.method().as_str() == method)
            });
            if matches {
                state.in_flight += 1;
                state.arrived_count += 1;
                Some((state.generation, self.notify.notified()))
            } else {
                None
            }
        };

        let Some((generation, notified)) = matched else {
            return next.run(request).await;
        };
        let mut guard = HeldGuard {
            gate: Arc::clone(&self),
            generation,
            completed: false,
        };
        notified.await;
        let response = next.run(request).await;
        guard.completed = true;
        response
    }

    /// Spawn a loopback-only HTTP control server exposing `/arm`, `/status`,
    /// `/release`, and `/reset`.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Io`] when binding `127.0.0.1:0` fails.
    pub async fn spawn_control_server(
        self: Arc<Self>,
    ) -> Result<(String, tokio::task::JoinHandle<()>), WyrdTestServerError> {
        let router = Router::new()
            .route("/arm", post(handle_arm))
            .route("/status", get(handle_status))
            .route("/release", post(handle_release))
            .route("/reset", post(handle_reset))
            .with_state(self);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        let addr = listener
            .local_addr()
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok((format!("http://{addr}"), handle))
    }
}

/// Handle `POST /arm`.
async fn handle_arm(
    State(gate): State<Arc<RequestGate>>,
    Json(body): Json<ArmRequest>,
) -> Response {
    gate.arm(body.path_contains, body.method);
    Json(gate.status()).into_response()
}

/// Handle `GET /status`.
async fn handle_status(State(gate): State<Arc<RequestGate>>) -> Json<GateStatus> {
    Json(gate.status())
}

/// Handle `POST /release`.
async fn handle_release(State(gate): State<Arc<RequestGate>>) -> Json<GateStatus> {
    gate.release();
    Json(gate.status())
}

/// Handle `POST /reset`.
async fn handle_reset(State(gate): State<Arc<RequestGate>>) -> Json<GateStatus> {
    gate.reset();
    Json(gate.status())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_guard_from_prior_generation_does_not_corrupt_reset_counters() {
        let gate = RequestGate::new();
        gate.arm("/credentials".to_owned(), Some("GET".to_owned()));
        let gen_1 = gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        gate.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .in_flight = 1;
        let stale_guard = HeldGuard {
            gate: Arc::clone(&gate),
            generation: gen_1,
            completed: false,
        };

        gate.reset();
        gate.arm("/credentials".to_owned(), Some("GET".to_owned()));
        drop(stale_guard);

        let status = gate.status();
        assert_eq!(status.in_flight, 0);
        assert_eq!(status.cancelled_count, 0);
        assert_eq!(status.completed_count, 0);
    }
}
