//! Saved sites and bookmarks, persisted as JSON in the platform config dir.
//! Passwords are never written to disk.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Site {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Optional path to a private key file.
    pub key_file: String,
    /// Optional remote directory to open after login.
    pub remote_dir: String,
    /// Optional local directory to open after login.
    pub local_dir: String,
}

impl Site {
    pub fn new() -> Self {
        Site {
            port: 22,
            ..Default::default()
        }
    }

    /// `user@host` or `user@host:port`, used as a label and bookmark scope.
    pub fn address(&self) -> String {
        if self.port == 22 || self.port == 0 {
            format!("{}@{}", self.user, self.host)
        } else {
            format!("{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Bookmark {
    pub name: String,
    pub path: String,
    /// For remote bookmarks: the host it belongs to. Empty = any host.
    pub host: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub sites: Vec<Site>,
    pub local_bookmarks: Vec<Bookmark>,
    pub remote_bookmarks: Vec<Bookmark>,
    pub show_hidden: bool,
    /// Width of the local pane as a fraction of the window (0..1).
    pub split: f32,
    /// Most recent first.
    pub recent_syncs: Vec<RecentSync>,
}

/// Which way a folder synchronisation copies files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncDir {
    #[default]
    Both,
    Upload,
    Download,
}

/// What to do with a file that exists on both sides but differs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolve {
    /// Keep the later-modified version.
    #[default]
    Newer,
    /// Keep the larger version.
    Larger,
    /// Keep the newer version under the name and save the other as "name (copy)".
    KeepBoth,
    Skip,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RecentSync {
    /// `Site::address()` of the server.
    pub host: String,
    pub local: String,
    pub remote: String,
    pub direction: SyncDir,
    pub resolve: Resolve,
    /// Unix time of the last run.
    pub when: i64,
}

impl Default for Config {
    fn default() -> Self {
        Config { sites: Vec::new(), local_bookmarks: Vec::new(), remote_bookmarks: Vec::new(), show_hidden: false, split: 0.5, recent_syncs: Vec::new() }
    }
}

fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("EZSCP_CONFIG") {
        return Some(PathBuf::from(p));
    }
    Some(dirs::config_dir()?.join("ezscp").join("config.json"))
}

impl Config {
    pub fn load() -> Self {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or("no config directory on this platform")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Write-then-rename so a crash can't leave a truncated config.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }
}
