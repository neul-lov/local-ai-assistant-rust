//! Infrastructure: the SQLite database (port of `lai_core.infrastructure.db` and
//! `lai_core.infrastructure.models.registry`).
//!
//! * [`SqliteDatabase`]: startup checks, corruption recovery, backups, pragmas and migrations; all
//!   access runs on blocking worker threads through [`SqliteDatabase::run`].
//! * Stores implementing the contracts: [`SqliteAuditLog`], [`SqliteSettingsStore`],
//!   [`SqlitePermissionGrantStore`], [`SqliteChatStore`], [`SqliteMemoryStore`],
//!   [`SqliteContextStore`], [`SqliteAgentStore`], [`SqliteNotificationOutbox`] and
//!   [`SqliteModelRegistry`].
//!
//! The schema and its migrations are byte-identical to the Python core's, and every timestamp and
//! JSON column is written in the Python core's format, so either core opens the other's database.

pub mod account_store;
pub mod agent_store;
pub mod connection;
pub mod context_store;
pub mod database;
pub mod login_store;
pub mod maintenance;
pub mod memory_store;
pub mod migrations_runner;
pub mod model_registry;
pub mod notification_store;
pub mod pyjson;
pub mod redact;
pub mod repositories;
pub mod scheduler_store;
pub mod sql;
pub mod stores;

pub use account_store::SqliteAccountStore;
pub use agent_store::SqliteAgentStore;
pub use connection::{detect_capabilities, open_connection, read_pragmas, SqliteCapabilities};
pub use context_store::SqliteContextStore;
pub use database::{is_corruption_error, SqliteDatabase};
pub use login_store::SqliteSiteLoginStore;
pub use memory_store::{archive_in, SqliteMemoryStore};
pub use migrations_runner::{load_migrations, Migration, MigrationRunner};
pub use model_registry::SqliteModelRegistry;
pub use notification_store::SqliteNotificationOutbox;
pub use repositories::{SqliteAuditLog, SqliteSettingsStore};
pub use scheduler_store::SqliteSchedulerStore;
pub use sql::transaction;
pub use stores::{SqliteChatStore, SqlitePermissionGrantStore};
