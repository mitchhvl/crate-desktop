//! The engine behind Crate: everything except the window.

pub mod analysis;
pub mod cookies;
pub mod core;
pub mod cover;
pub mod deezer;
pub mod engine;
pub mod error;
pub mod fsx;
pub mod history;
pub mod http;
pub mod innertube;
pub mod journal;
pub mod key;
pub mod library;
pub mod logs;
pub mod matcher;
pub mod model;
pub mod naming;
pub mod oauth;
pub mod paths;
pub mod platform;
pub mod playlist_file;
pub mod playlists;
pub mod process;
pub mod queue;
pub mod scan;
pub mod settings;
pub mod shazam;
pub mod soundcloud;
pub mod source;
pub mod spotify;
pub mod tags;
#[cfg(test)]
mod testing;
pub mod tidal;
pub mod tools;
pub mod transcode;
pub mod util;
pub mod vault;
pub mod ytdlp;
pub mod ytmusic;

pub use error::{Error, Result};
