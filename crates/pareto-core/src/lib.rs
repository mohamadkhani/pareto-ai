//! pareto-core: the engine behind the pareto gateway.
//!
//! The library owns the catalog, routing, upstream adapters, the chat pipeline,
//! usage accounting, provider pricing, provider events, credential secrets,
//! and the `RateCard`/`Quota`/`ModelAccess` seams. It contains no route,
//! session, API-key, admin, TLS, setup, or process entry-point code; those are
//! the HTTP host's (`pareto-gateway`, liria). See
//! `docs/adr/0008-core-gateway-split.md`.
//!
//! This crate owns the SQLite schema definition: the frozen gateway range
//! (`0001`-`0032`), the gateway's forward range (`5001`+), and the engine range
//! (`1001`+, where `1001` is the squashed engine baseline). A host merges its
//! ranges with [`migrator_for_host`] and opens the pool through
//! [`db::open_pool`].
//!
//! Boundary: this crate never contains sale prices, plans, credits, payments,
//! or Telegram. Provider-cost accounting is exposed through the `RateCard` and
//! `Quota` seams, and raw usage through [`usage::lookup`].

pub mod aliases;
pub mod audit;
pub mod benchmark_sync;
pub mod benchmarks;
pub mod breaker;
pub mod catalog;
pub mod chat;
pub mod combos;
pub mod connectors;
pub mod db;
pub mod engine;
pub mod error;
pub mod events;
pub mod expression;
pub mod master_key;
pub mod mix;
pub mod model_identity;
pub mod money;
pub mod offering_test;
pub mod presets;
pub mod pricing;
pub mod probe;
pub mod protocol;
pub mod quota;
pub mod rate_card;
pub mod reported_cost;
pub mod reports;
pub mod routing;
pub mod secrets;
pub mod supervisor;
pub mod telemetry;
#[cfg(test)]
pub mod test_support;
pub mod time;
pub mod ulid;
pub mod upstream;
pub mod usage;

// The schema contract with every host built on this crate. Re-exported at the
// root so a consumer can merge its own range and open a pool without depending
// on the module layout.
pub use db::{
    ENGINE_MIGRATOR, GATEWAY_FORWARD_MIGRATOR, LEGACY_MIGRATOR, migrator_for_host, open_pool,
};
