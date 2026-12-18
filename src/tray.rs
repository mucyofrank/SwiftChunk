//! System tray support for SwiftChunk.
//!
//! A placeholder module so the app builds without a tray loop. The tray
//! actions can be wired here later.

#![allow(dead_code)]

// The tray and notification crates are kept for the tray build.
use notify_rust as _;
use tray_icon as _;

/// Start the tray icon, if one is configured.
pub fn init() {}
