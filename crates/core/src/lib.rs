//! Shared core of hyprdwell: Hyprland protocol parsing, the event → interval
//! state machine, storage, and aggregation for the views.
//!
//! Everything except [`db`], and the file reads in [`apps`], [`config`] and
//! [`steam`], is pure: no sockets, no files, no clocks. The daemon does the
//! I/O and feeds these modules plain values, so they can be unit-tested with
//! scripted inputs.

pub mod apps;
pub mod config;
pub mod db;
pub mod hyprland;
pub mod privacy;
pub mod recorder;
pub mod steam;
pub mod summary;
