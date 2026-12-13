//! CPZed fork: the Deliverables panel (right dock). Shows the collector's
//! workstream > task > item tree with progress, link chips, owners and PR
//! deliverables. The collector runs only while the panel is visible.

mod model;
mod panel;
mod row_chips;
mod rows;
mod runner;
mod scope;
mod store;
mod style;

pub use panel::{DeliverablesPanel, show_thread};
pub use row_chips::{ActiveSource, RowChip, RowChipStore, chips_for};
pub use scope::{session_ids, with_descendants};
