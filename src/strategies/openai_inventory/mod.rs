//! OPENAI paired inventory. Strategy code never owns credentials or transports.
pub mod config;
pub mod market;
pub use market::MarketPair;
pub mod account_binding;
// Offline risk-regression fixtures are not part of the running trading program.
#[cfg(test)]
#[path = "test_support.rs"]
mod comparison;
pub mod charts;
pub mod entry_mean;
pub mod entry_margin;
pub mod entry_availability;
pub mod accounting;
mod lighter_vwap;
#[cfg(test)]
mod lighter_vwap_tests;
pub mod alerts;
pub mod liquidation;
pub mod execution;
pub mod emergency_exit;
#[cfg(test)]
mod emergency_exit_tests;
#[cfg(feature="openai-inventory-live")]
pub mod live;
// Public metadata validation is shared by account bootstrap and market feeds.
pub mod bootstrap_diagnostics;
pub mod live_orphan;
pub mod model;
pub mod moving;
pub mod rules_upgrade;
pub mod service;
mod manual_recovery;
pub mod manual_entry;
pub mod store;
pub mod strategy;
pub mod venue;
#[cfg(any(test, feature="paper-runtime"))]
pub mod paper_funding;
pub use config::*;
pub use model::*;
pub use service::*;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod parallel_close_tests;
#[cfg(test)]
mod parallel_entry_tests;
#[cfg(test)]
mod liquidation_tests;
#[cfg(test)]
mod live_limits_tests;
#[cfg(test)]
mod accounting_tests;
#[cfg(test)]
mod profit_decay_tests;
#[cfg(test)]
mod time_quota_tests;
#[cfg(test)]
mod entry_guard_tests;

pub mod feed;
