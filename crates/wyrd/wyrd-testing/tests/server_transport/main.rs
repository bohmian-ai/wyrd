//! Transport, OpenAPI, protected ingress, gRPC, bulk-load, startup, and
//! sandbox-worker server journeys.
//!
//! Includes the S08 client transport journeys (`bifrost_grpc_loopback`,
//! `client_grpc_tls`, `pg_auth_e2e_against_fixture`, `startup_image_journey`)
//! alongside the S09 server transport modules.

mod bifrost_grpc_loopback;
mod client_grpc_tls;
mod pg_auth_e2e_against_fixture;
mod pg_bifrost_bulk_load_journeys;
mod pg_grpc_ingest_smoke;
mod pg_grpc_smoke;
mod pg_merge_http_protected;
mod pg_openapi_contract;
mod pg_router_smoke;
mod sandbox_worker;
mod startup_image_journey;
