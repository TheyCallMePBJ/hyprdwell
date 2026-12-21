//! Shared core of hyprdwell: data model, Hyprland protocol parsing and
//! (later) the event → interval state machine, DB queries and aggregation.
//!
//! Everything in this crate is pure: no sockets, no files, no clocks. The
//! daemon and the TUI do the I/O and feed this crate plain values, so it can be
//! unit-tested with scripted inputs.

pub mod hyprland;
pub mod recorder;
