//! Persistence layer of the Rust port (`apps/server/src` sqlite/store/history/
//! checkpoint/data-location ports). See `PORT.md`.
//!
//! - [`Store`]: the SQLite event log and everything stored beside it, with a schema
//!   and migrations identical to the TS build, so either build opens the other's database.
//! - [`StoreHandle`]: the store on a dedicated writer thread for async callers;
//!   streamed appends queued together share one transaction.
//! - [`history`]: compact replays, bounded pages and the indexed tail reader.
//! - [`data_location`], [`data_lease`], [`credentials`]: where the data lives, who
//!   owns it, and the OS credential store.

pub mod checkpoint_index;
pub mod credentials;
pub mod data_lease;
pub mod data_location;
pub mod error;
mod handle;
pub mod history;
pub mod inbox_projection;
pub mod json;
pub mod recorded_delta_buffer;
pub mod schema;
mod schema_sql;
pub mod search;
mod store;
pub mod subagent_runs;
pub mod thread_deletes;
pub mod usage;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use error::{Result, StoreError};
pub use handle::StoreHandle;
pub use store::events::InterruptOptions;
pub use store::queue::{NewQueuedTurn, QueueDirection};
pub use store::replay_cache::TailReplay;
pub use store::settings_store::DEFAULT_ACCOUNT_ID;
pub use store::types::*;
pub use store::{Store, restart_interruption_message};

/// The product's current name, as `packages/contracts/src/product.ts` spells it.
pub const PRODUCT_NAME: &str = "Egoista";

/// Names the product had before [`PRODUCT_NAME`]; stored chats keep the text of their day.
pub const EARLIER_PRODUCT_NAMES: &[&str] = &["TasteCode"];

/// One text in the wording of every name, current first, without repeats.
pub fn in_every_product_name(text: impl Fn(&str) -> String) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    for name in std::iter::once(PRODUCT_NAME).chain(EARLIER_PRODUCT_NAMES.iter().copied()) {
        let value = text(name);
        if !texts.contains(&value) {
            texts.push(value);
        }
    }
    texts
}
