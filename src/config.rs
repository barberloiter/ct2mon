use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Backend {
    pub name: String,
    pub url: String,
    pub api_key: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DashboardConfig {
    #[serde(default = "default_dashboard_panels")]
    pub panels: Vec<String>,
    #[serde(default = "default_dashboard_columns")]
    pub max_columns: usize,
}

fn default_dashboard_panels() -> Vec<String> {
    ["memory", "network", "disk", "cpu", "gpu", "top"]
        .iter()
        .map(|id| id.to_string())
        .collect()
}

fn default_dashboard_columns() -> usize {
    3
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            panels: default_dashboard_panels(),
            max_columns: default_dashboard_columns(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub backends: Vec<Backend>,
    pub active: usize,
    pub poll_ms: u64,
    #[serde(default)]
    pub dashboard: DashboardConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backends: vec![Backend {
                name: "local".into(),
                url: "http://127.0.0.1:8085".into(),
                api_key: std::env::var("TRANSLATE_API_KEY").unwrap_or_default(),
            }],
            active: 0,
            poll_ms: 1000,
            dashboard: DashboardConfig::default(),
        }
    }
}

pub fn config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config")
        });
    base.join("ct2mon").join("config.json")
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<Config>(&text) {
                if !text.contains("\"dashboard\"") {
                    cfg.save();
                }
                return cfg;
            }
        }
        Config::default()
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fs::write(&path, text);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn active_backend(&self) -> Option<&Backend> {
        self.backends.get(self.active)
    }
}
