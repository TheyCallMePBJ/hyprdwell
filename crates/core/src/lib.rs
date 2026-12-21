//! Shared core of hyprdwell: Hyprland protocol parsing, the event → interval
//! state machine, and storage.
//!
//! Everything except [`db`] is pure: no sockets, no files, no clocks. The
//! daemon does the I/O and feeds these modules plain values, so they can be
//! unit-tested with scripted inputs.

pub mod db;
pub mod hyprland;
pub mod recorder;
