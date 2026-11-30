//! Snapshot publication: the checks that decide whether an image state
//! may be appended to the label's commit chain.
//!
//! The image is read while the VM runs, so the wrapper freezes the guest
//! filesystem around the call. A snapshot publishes only when the image
//! shows the freeze was in effect — `needs_recovery` clear and the journal
//! empty on a journaled image — and, on journal-less images, when every
//! inode the walk visited still has the same stability fields. A lost
//! freeze therefore costs a snapshot, never a torn commit.

pub mod gate;

pub use gate::{Gate, GateReport, stability_gates, state_gates};
