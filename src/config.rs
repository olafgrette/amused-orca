use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub default_session_id: String,
    pub poll_seconds: u64,
    pub remind_seconds: i64,
    pub fuse_wakes_per_chat_hour: usize,
}
pub fn canonical(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == id)
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let cfg: Self = toml::from_str(&fs::read_to_string(path).context("read configuration")?)
            .map_err(|_| anyhow::anyhow!("invalid configuration, see config.example.toml"))?;
        ensure!(
            canonical(&cfg.default_session_id),
            "expected canonical default_session_id"
        );
        ensure!(
            (1..=86400).contains(&cfg.poll_seconds)
                && (1..=31_536_000).contains(&cfg.remind_seconds)
                && cfg.fuse_wakes_per_chat_hour > 0,
            "invalid interval or fuse"
        );
        Ok(cfg)
    }
}
