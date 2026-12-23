//! krinolm-core: the reusable core of the LLM router.
//!
//! Step 1 (this version) is a transparent observation proxy: every request is
//! forwarded to the upstream Anthropic API byte-for-byte, while the proxy
//! extracts request features and response usage and logs them to SQLite.
//! No routing decision is applied yet.

pub mod adapt;
pub mod budget;
pub mod config;
pub mod dashboard;
pub mod events;
pub mod features;
pub mod providers;
pub mod proxy;
pub mod replay;
pub mod report;
pub mod router_config;
pub mod routing;
pub mod server;
pub mod store;
pub mod usage;

pub use config::ProxyConfig;
pub use proxy::{build_router, AppState};
pub use store::{LogRecord, Store, StoreHandle};

/// Re-exported so dependents can name the connection type without their own dependency.
pub use rusqlite;
