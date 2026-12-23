//! Vala query HTTP surface: the pre-DataFusion SQL safety floor, the RBAC-gated
//! sync (raw Arrow IPC) and async (validate-before-enqueue) query service
//! functions, and their axum adapters.
//!
//! Sits next to `bifrost` and `storage`: it reuses the same `Caller`, RBAC
//! `AnalyticsState`, Redux catalog handle, and single `WyrdErrorResponse`. Providers are
//! built per request and scoped to the caller's tenant — never a shared
//! `SessionContext` — so cross-tenant reads are impossible before planning.

pub mod collect;
pub mod executions;
pub mod floor;
pub mod routes;
pub mod scheduled;
pub mod service;
pub mod sql;

pub use sql::{
    RowMap, Statement, bind_bool, bind_f64, bind_i64, bind_i64_list, bind_in_list, bind_str,
    bind_ts, opt_bool, opt_f64, opt_f64_list, opt_i64, opt_json_value, opt_str, opt_str_list,
    opt_ts, opt_u64, opt_u64_list, projection_error, req_bool, req_f64, req_i64, req_str, req_ts,
    req_u64, ts_param, validate_range,
};
