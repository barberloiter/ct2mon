use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::module;

/// How to read token usage from a backend.
///
/// - `auto`: probe the backend and pick the most precise available source.
/// - `proxy`: use the built-in reverse proxy (only while it is running).
/// - `slots`: poll llama.cpp `GET /slots` (live, per generated token).
/// - `metrics`: require the Prometheus `GET /metrics` endpoint.
/// - `capture`: sniff local plaintext HTTP SSE traffic (needs root/CAP_NET_RAW).
/// - `stats`: require the ct2 `GET /stats` endpoint.
/// - `probe`: measure speed by issuing small generation requests.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Auto,
    Proxy,
    Slots,
    Metrics,
    Capture,
    Stats,
    Probe,
}

impl Default for Mode {
    fn default() -> Self {
        Mode::Auto
    }
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Proxy => "proxy",
            Mode::Slots => "slots",
            Mode::Metrics => "metrics",
            Mode::Capture => "capture",
            Mode::Stats => "stats",
            Mode::Probe => "probe",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Mode::Auto => Mode::Proxy,
            Mode::Proxy => Mode::Slots,
            Mode::Slots => Mode::Metrics,
            Mode::Metrics => Mode::Capture,
            Mode::Capture => Mode::Stats,
            Mode::Stats => Mode::Probe,
            Mode::Probe => Mode::Auto,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Backend {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub mode: Mode,
    /// Model name used for speed probes. Empty means "take the first model
    /// reported by `GET /v1/models`".
    #[serde(default)]
    pub model: String,
}

impl Backend {
    pub fn port(&self) -> Option<u16> {
        crate::api::parse_http_url(&self.url)
            .ok()
            .map(|(_, port, _)| port)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DashboardConfig {
    /// Ordered flat list of dashboard module ids (see `module::MODULES`).
    ///
    /// `None` means the field was absent from the config file, which triggers
    /// migration from the legacy `panels` list or the built-in defaults.
    /// Ignored (and dropped on save) when `rows` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<Vec<String>>,
    /// Custom layout: one entry per screen row, each entry listing the modules
    /// that sit side by side in that row. Takes precedence over `modules`.
    ///
    /// `None` means the field is absent, so the rows are derived from the flat
    /// `modules` list. An explicit empty list hides every module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<Vec<String>>>,
    /// Legacy text-panel list. Read for backward compatibility and dropped on
    /// the next save; new configs only use `modules` or `rows`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panels: Option<Vec<String>>,
    #[serde(default = "default_dashboard_columns")]
    pub max_columns: usize,
}

fn default_dashboard_columns() -> usize {
    3
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            modules: Some(module::default_ids()),
            rows: None,
            panels: None,
            max_columns: default_dashboard_columns(),
        }
    }
}

impl DashboardConfig {
    /// Configured screen rows, when the user described them explicitly.
    /// Each inner list is one horizontal row of module ids.
    pub fn row_ids(&self) -> Option<Vec<Vec<String>>> {
        self.rows.clone()
    }

    /// Effective module ids, applying the migration precedence:
    /// `rows` > `modules` > legacy `panels` > built-in defaults.
    ///
    /// Before modularisation the four graphs and the two token modules were
    /// always visible, while `panels` only selected the bottom text grid.
    /// Migrating therefore keeps those fixed sections and appends the mapped
    /// text modules, so an existing config looks the same after the upgrade.
    pub fn module_ids(&self) -> Vec<String> {
        if let Some(rows) = &self.rows {
            let mut ids: Vec<String> = Vec::new();
            let mut seen = HashSet::new();
            for row in rows {
                for id in row {
                    if seen.insert(id.clone()) {
                        ids.push(id.clone());
                    }
                }
            }
            return ids;
        }
        if let Some(modules) = &self.modules {
            return modules.clone();
        }

        let mut ids: Vec<String> = [
            "memory-graph",
            "swap-graph",
            "disk-graph",
            "cpu-graph",
            "gpu0-graph",
            "gpu1-graph",
            "gpu2-graph",
            "token-txt",
            "token-graph",
        ]
        .iter()
        .map(|id| (*id).to_string())
        .collect();

        match &self.panels {
            Some(panels) => ids.extend(
                panels
                    .iter()
                    .filter_map(|panel| module::legacy_panel_id(panel))
                    .map(str::to_string),
            ),
            None => ids.extend(
                ["memory", "network", "disk", "cpu", "gpu", "top"]
                    .iter()
                    .filter_map(|panel| module::legacy_panel_id(panel))
                    .map(str::to_string),
            ),
        }
        ids
    }

    fn sanitize(&mut self) {
        self.max_columns = self.max_columns.clamp(1, 6);
        // A custom layout is the layout: validate the ids inside it and drop
        // the flat lists so only `rows` is written back.
        let configured = self.rows.take();
        match configured {
            Some(rows) => {
                let mut seen = HashSet::new();
                let mut cleaned: Vec<Vec<String>> = rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .filter(|id| module::find(id).is_some())
                            .filter(|id| seen.insert(id.clone()))
                            .collect()
                    })
                    .collect();
                cleaned.retain(|row| !row.is_empty());
                self.rows = Some(cleaned);
                self.modules = None;
            }
            None => {
                let mut seen = HashSet::new();
                let ids: Vec<String> = self
                    .module_ids()
                    .into_iter()
                    .filter(|id| module::find(id).is_some())
                    .filter(|id| seen.insert(id.clone()))
                    .collect();
                self.modules = Some(ids);
            }
        }
        self.panels = None;
    }
}

/// Optional built-in reverse proxy. Clients point their `base_url` at
/// `http://<listen>/v1`; every request is forwarded to the active backend and
/// the response (JSON or SSE) is inspected for token usage. This is the only
/// source that works for OpenAI-compatible servers which expose neither
/// `/stats` nor `/metrics`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProxyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_proxy_listen")]
    pub listen: String,
    /// Add `stream_options.include_usage=true` to streaming completion
    /// requests so servers such as llama.cpp return the exact final usage.
    /// Off by default because a few strict servers may reject the field.
    #[serde(default)]
    pub include_usage: bool,
}

fn default_proxy_listen() -> String {
    "127.0.0.1:8090".to_string()
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_proxy_listen(),
            include_usage: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub backends: Vec<Backend>,
    pub active: usize,
    pub poll_ms: u64,
    /// Refresh interval of the process (System) page in milliseconds. Clamped to
    /// 1000-15000.
    #[serde(default = "default_proc_ms")]
    pub proc_ms: u64,
    /// Interval between active speed probes, used only when a backend exposes
    /// no usage counters. Clamped to 2000-120000.
    #[serde(default = "default_probe_ms")]
    pub probe_ms: u64,
    /// Tokens generated by each probe request. Clamped to 16-512.
    #[serde(default = "default_probe_tokens")]
    pub probe_tokens: u64,
    #[serde(default)]
    pub dashboard: DashboardConfig,
    #[serde(default)]
    pub proxy: ProxyConfig,
    /// Self-documenting usage notes, kept inside the config file in English so
    /// the file explains itself when opened from the TUI (`c` on Settings).
    /// Always written back on save; edits to it are preserved.
    #[serde(default = "default_usage")]
    pub usage: String,
}

/// English usage notes embedded in the config file (see `Config::usage`).
pub const USAGE: &str = r#"ct2mon configuration. Press c on the Settings page to open this file in
$VISUAL/$EDITOR; changes are re-read when the editor closes.

backends[]  one entry per translation backend:
  name        label shown in Settings (any text)
  url         base URL, e.g. http://127.0.0.1:8085
  api_key     API key sent as Authorization (may be empty)
  mode        rate source: auto | proxy | slots | metrics | capture | stats | probe
              auto picks the most precise available: slots > metrics > stats > capture
  model       model name used by the speed probe ("" = first model from /v1/models)

active          index into backends[] of the backend currently in use
poll_ms         UI refresh interval in ms (200-10000)
proc_ms         process page sampling interval in ms (1000-15000)
probe_ms        interval between speed probes in ms (2000-120000)
probe_tokens    tokens generated per probe (16-512)

dashboard.modules  ordered list of modules to show, top to bottom:
  graphs  memory-graph swap-graph disk-graph cpu-graph gpu0-graph gpu1-graph gpu2-graph
  token   token-txt (rate cards)  token-graph (history)
  text    memory-txt network-txt disk-txt cpu-txt gpu-txt top-txt
  unknown ids are ignored; an empty list hides every module.
dashboard.max_columns  columns for the text grid (1-6)

dashboard.rows  optional custom layout: one entry per screen row, and inside
  each entry the modules placed side by side, left to right. It overrides
  dashboard.modules entirely. Example (3 rows):
    "rows": [
      [ "cpu-graph", "gpu0-graph", "memory-txt" ],
      [ "token-txt" ],
      [ "disk-txt", "network-txt", "top-txt" ]
    ]
  Rows keep their natural height (graphs 5, token cards 4, token history 6,
  text panels 8+ lines) and the leftover screen height goes to the rows that
  contain text panels. A module may only appear in one row.
  Without dashboard.rows the rows are derived automatically: graphs first,
  then the token modules, then the text grid.

proxy  built-in reverse proxy for servers that export no usage:
  enabled        true/false
  listen         host:port the proxy listens on, e.g. 127.0.0.1:8090
  include_usage  add stream_options.include_usage for exact streaming counts

See `ct2mon --help` for CLI selectors (ct2mon cpu, ct2mon token, ...).

Only one monitor runs at a time: a second launch exits and says which pid holds it,
so the Ctrl+Shift+Esc shortcut raises the open window instead of starting a rival
monitor. Pass --allow-multiple to run several instances on purpose.
"#;

fn default_usage() -> String {
    USAGE.to_string()
}

fn default_probe_ms() -> u64 {
    10_000
}

fn default_proc_ms() -> u64 {
    3_000
}

fn default_probe_tokens() -> u64 {
    64
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backends: vec![Backend {
                name: "local".into(),
                url: "http://127.0.0.1:8085".into(),
                api_key: std::env::var("TRANSLATE_API_KEY").unwrap_or_default(),
                mode: Mode::Auto,
                model: String::new(),
            }],
            active: 0,
            poll_ms: 1000,
            proc_ms: default_proc_ms(),
            probe_ms: default_probe_ms(),
            probe_tokens: default_probe_tokens(),
            dashboard: DashboardConfig::default(),
            proxy: ProxyConfig::default(),
            usage: default_usage(),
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
            if let Ok(mut cfg) = serde_json::from_str::<Config>(&text) {
                cfg.sanitize();
                if !text.contains("\"dashboard\"")
                    || !text.contains("\"proxy\"")
                    || !text.contains("\"proc_ms\"")
                    || (!text.contains("\"modules\"") && !text.contains("\"rows\""))
                    || !text.contains("\"usage\"")
                {
                    cfg.save();
                }
                return cfg;
            }
        }
        Config::default()
    }

    pub fn sanitize(&mut self) {
        self.poll_ms = self.poll_ms.clamp(200, 10_000);
        self.proc_ms = self.proc_ms.clamp(1_000, 15_000);
        self.probe_ms = self.probe_ms.clamp(2_000, 120_000);
        self.probe_tokens = self.probe_tokens.clamp(16, 512);
        self.dashboard.sanitize();
        if self.proxy.listen.trim().is_empty() {
            self.proxy.listen = default_proxy_listen();
        }
        if self.active >= self.backends.len() {
            self.active = self.backends.len().saturating_sub(1);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dashboard(json: &str) -> DashboardConfig {
        let mut dashboard: DashboardConfig = serde_json::from_str(json).unwrap();
        dashboard.sanitize();
        dashboard
    }

    #[test]
    fn legacy_panels_migrate_and_keep_fixed_sections() {
        let dashboard = dashboard(r#"{"panels":["memory","cpu","top"],"max_columns":2}"#);
        assert_eq!(
            dashboard.modules,
            Some(vec![
                "memory-graph".to_string(),
                "swap-graph".to_string(),
                "disk-graph".to_string(),
                "cpu-graph".to_string(),
                "gpu0-graph".to_string(),
                "gpu1-graph".to_string(),
                "gpu2-graph".to_string(),
                "token-txt".to_string(),
                "token-graph".to_string(),
                "memory-txt".to_string(),
                "cpu-txt".to_string(),
                "top-txt".to_string()
            ])
        );
        assert!(dashboard.panels.is_none());
    }

    #[test]
    fn explicit_empty_legacy_panels_keep_fixed_sections() {
        let dashboard = dashboard(r#"{"panels":[]}"#);
        assert_eq!(
            dashboard.modules,
            Some(vec![
                "memory-graph".to_string(),
                "swap-graph".to_string(),
                "disk-graph".to_string(),
                "cpu-graph".to_string(),
                "gpu0-graph".to_string(),
                "gpu1-graph".to_string(),
                "gpu2-graph".to_string(),
                "token-txt".to_string(),
                "token-graph".to_string()
            ])
        );
    }

    #[test]
    fn explicit_modules_win_over_legacy_panels() {
        let dashboard =
            dashboard(r#"{"modules":["cpu-graph"],"panels":["memory","network"]}"#);
        assert_eq!(dashboard.modules, Some(vec!["cpu-graph".to_string()]));
    }

    #[test]
    fn explicit_empty_modules_stay_empty() {
        let dashboard = dashboard(r#"{"modules":[]}"#);
        assert_eq!(dashboard.modules, Some(Vec::new()));
    }

    #[test]
    fn unknown_modules_are_dropped() {
        let dashboard = dashboard(r#"{"modules":["cpu-graph","nope","cpu-graph","cpu-txt"]}"#);
        assert_eq!(
            dashboard.modules,
            Some(vec!["cpu-graph".to_string(), "cpu-txt".to_string()])
        );
    }

    #[test]
    fn max_columns_is_clamped() {
        assert_eq!(dashboard(r#"{"max_columns":0}"#).max_columns, 1);
        assert_eq!(dashboard(r#"{"max_columns":99}"#).max_columns, 6);
    }

    #[test]
    fn empty_config_uses_default_modules() {
        let dashboard = dashboard("{}");
        assert_eq!(dashboard.modules, Some(module::default_ids()));
    }

    #[test]
    fn config_defaults_to_bundled_usage() {
        let cfg = Config::default();
        assert_eq!(cfg.usage, USAGE);
        assert!(!cfg.usage.trim().is_empty());
    }

    #[test]
    fn config_without_usage_gets_default() {
        let cfg: Config = serde_json::from_str(r#"{"backends":[], "active":0, "poll_ms":1000}"#)
            .unwrap();
        assert_eq!(cfg.usage, USAGE);
    }

    #[test]
    fn config_preserves_custom_usage_on_roundtrip() {
        let cfg: Config = serde_json::from_str(
            r#"{"backends":[],"active":0,"poll_ms":1000,"usage":"my notes"}"#,
        )
        .unwrap();
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(text.contains("\"my notes\""));
    }

    #[test]
    fn custom_rows_win_and_drop_the_flat_lists() {
        let dashboard = dashboard(
            r#"{"modules":["cpu-txt"],"panels":["memory"],
               "rows":[["cpu-graph","gpu0-graph"],["token-txt"],["disk-txt","top-txt"]]}"#,
        );
        assert_eq!(
            dashboard.rows,
            Some(vec![
                vec!["cpu-graph".to_string(), "gpu0-graph".to_string()],
                vec!["token-txt".to_string()],
                vec!["disk-txt".to_string(), "top-txt".to_string()],
            ])
        );
        assert_eq!(dashboard.modules, None);
        assert_eq!(dashboard.panels, None);
        // The flat id list is still derivable, which is what the CLI/lookup uses.
        assert_eq!(
            dashboard.module_ids(),
            vec![
                "cpu-graph",
                "gpu0-graph",
                "token-txt",
                "disk-txt",
                "top-txt",
            ]
        );
    }

    #[test]
    fn custom_rows_drop_unknown_and_duplicate_ids() {
        let dashboard = dashboard(
            r#"{"rows":[["cpu-graph","nope","cpu-graph"],["ghost"],[]]}"#,
        );
        assert_eq!(
            dashboard.rows,
            Some(vec![vec!["cpu-graph".to_string()]])
        );
    }

    #[test]
    fn explicit_empty_rows_stay_empty() {
        let dashboard = dashboard(r#"{"rows":[]}"#);
        assert_eq!(dashboard.rows, Some(Vec::new()));
        assert_eq!(dashboard.modules, None);
        assert!(dashboard.module_ids().is_empty());
    }

    #[test]
    fn rows_roundtrip_without_the_flat_field() {
        let cfg: Config = serde_json::from_str(
            r#"{"backends":[],"active":0,"poll_ms":1000,
               "dashboard":{"rows":[["cpu-graph"],["cpu-txt"]]}}"#,
        )
        .unwrap();
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(text.contains("\"rows\""));
        assert!(!text.contains("\"modules\""));
    }
}
