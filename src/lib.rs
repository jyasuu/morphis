//! Morphis — the database semantic layer for AI agents.
//!
//! Embed Morphis in your own Rust service instead of running the binary:
//!
//! ```no_run
//! use std::sync::Arc;
//! # async fn run() -> anyhow::Result<()> {
//! let config = Arc::new(morphis::Config::from_file("config.yaml")?);
//! let pool = morphis::db::connect(&config.database, config.limits.query_timeout_ms).await?;
//! let schema = morphis::schema::build_schema(config.clone(), pool.clone()).await;
//! // Mount `morphis::mcp::build_mcp_router(config, schema, pool)` on your
//! // Axum router, or execute GraphQL in-process via
//! // `morphis::schema::execute_guarded`.
//! # Ok(()) }
//! ```
//!
//! # Public API stability
//!
//! **Stable** (semver-covered): [`Config`] and its config structs,
//! [`db::connect`], [`schema::build_schema`],
//! [`schema::execute`]/[`schema::execute_guarded`], [`schema::Identity`],
//! [`mcp::build_mcp_router`], [`introspect::run`], [`semantic`], [`metrics`],
//! [`doctor`], [`config_diff`],
//! [`events`], [`quality`].
//!
//! **Internal but public** (`#[doc(hidden)]`, no stability guarantee): the
//! `approvals`, `auth`, `migrate` and `oauth` modules, plus everything else inside
//! `approvals`, `auth`, `migrate` and `webhooks` modules, plus everything else inside
//! `mcp` beyond `build_mcp_router`. They are `pub` only because the
//! `morphis` binary is a separate crate that wires them together; they may
//! change or disappear in any release. Table/search internals under
//! `schema` are `pub(crate)` and not reachable at all.

#[doc(hidden)]
pub mod approvals;
#[doc(hidden)]
pub mod auth;
pub mod config;
pub mod config_diff;
pub mod db;
pub mod doctor;
pub mod events;
pub mod introspect;
pub mod mcp;
pub mod metrics;
#[doc(hidden)]
pub mod migrate;
#[doc(hidden)]
pub mod oauth;
pub mod quality;
pub mod schema;
pub mod semantic;
#[doc(hidden)]
pub mod webhooks;

pub use config::Config;
