//! CPZed fork: the Deliverables panel (right dock). Shows the collector's
//! workstream > task > item tree with progress, link chips, owners and PR
//! deliverables. The collector runs only while the panel is visible.

mod model;
mod panel;
mod remote;
mod row_chips;
mod rows;
mod runner;
mod scope;
mod store;
mod style;

pub use panel::{DeliverablesPanel, follow_thread, show_thread};
pub use remote::{
    SshAttach, is_valid_host, parse_ssh_attach, qualify, reference_of_command, sole_host,
    sole_open_host,
};
pub use row_chips::{ActiveSource, RowChip, RowChipStore, chips_for};
pub use scope::{session_ids, with_descendants};
pub use store::set_collector_host;
