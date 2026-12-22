#[cfg(not(feature = "gpui-shell"))]
compile_error!("the `gpui-shell` feature (enabled by default) is required");

mod circle;
pub mod cli;
pub(crate) mod command_client;
pub mod config;
#[cfg(feature = "gpui-shell")]
pub mod gpui_shell;
pub mod http;
pub mod hyprland;
mod icon;
pub mod ipc;
pub mod kdeconnect;
pub mod latency;
#[cfg(feature = "lock-backend")]
pub mod lock;
pub mod media;
pub mod motion;
pub mod notifications;
mod overview;
pub mod preview;
pub mod setup;
pub mod state;
mod steam_controller;
pub mod system;
pub mod tarragon;
pub mod telemetry;
pub mod theme;
pub mod tray;
pub mod voice;
pub mod weather;
