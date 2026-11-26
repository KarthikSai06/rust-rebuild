use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub port: u16,
    pub pin: String,
    pub fps: u32,
    pub jpeg_quality: u32,
    #[serde(default = "default_typing_speed")]
    pub typing_speed_factor: f64,
    #[serde(default)]
    pub telegram_bot_token: String,
    #[serde(default)]
    pub telegram_chat_id: String,
    #[serde(default = "default_keyboard_profile")]
    pub keyboard_profile: String,
}

fn default_typing_speed() -> f64 { 1.0 }
fn default_keyboard_profile() -> String { "default".to_string() }

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 8762,
            pin: "1234".to_string(),
            fps: 30,
            jpeg_quality: 50,
            typing_speed_factor: 1.0,
            telegram_bot_token: String::new(),
            telegram_chat_id: String::new(),
            keyboard_profile: "default".to_string(),
        }
    }
}

#[allow(dead_code)]
pub type SharedConfig = Arc<RwLock<Config>>;

pub fn load_config(path: &PathBuf) -> Result<Config> {
    if path.exists() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Reading config from {}", path.display()))?;
        let cfg: Config = serde_json::from_str(&raw)
            .with_context(|| "Parsing config.json")?;
        tracing::info!("[config] Loaded from {}", path.display());
        Ok(cfg)
    } else {
        let cfg = Config::default();
        save_config(path, &cfg)?;
        tracing::info!("[config] Created default config at {}", path.display());
        Ok(cfg)
    }
}

pub fn save_config(path: &PathBuf, cfg: &Config) -> Result<()> {
    let raw = serde_json::to_string_pretty(cfg)?;
    std::fs::write(path, raw)?;
    Ok(())
}
