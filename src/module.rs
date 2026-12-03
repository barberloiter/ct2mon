//! Dashboard module registry.
//!
//! Every visible dashboard unit is described here. The registry is the single
//! source of truth for the config file, the CLI selectors and the UI layout,
//! so adding a module only needs one entry plus a render arm.

use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    Memory,
    Swap,
    Disk,
    Cpu,
    Network,
    Gpu,
    Top,
    Token,
}

impl Family {
    pub fn label(self) -> &'static str {
        match self {
            Family::Memory => "memory",
            Family::Swap => "swap",
            Family::Disk => "disk",
            Family::Cpu => "cpu",
            Family::Network => "network",
            Family::Gpu => "gpu",
            Family::Top => "top",
            Family::Token => "token",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Graph,
    Text,
}

impl View {
    pub fn label(self) -> &'static str {
        match self {
            View::Graph => "graph",
            View::Text => "text",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Graph,
    TokenCards,
    TokenCharts,
    Text,
}

/// Sections in the order they are stacked when the layout is derived from a
/// flat module list.
pub const SECTIONS: &[Section] = &[
    Section::Graph,
    Section::TokenCards,
    Section::TokenCharts,
    Section::Text,
];

impl Section {
    /// Smallest usable height (in terminal rows) for this kind of module.
    pub fn min_height(self) -> u16 {
        match self {
            Section::Graph => 5,
            Section::TokenCards => 4,
            Section::TokenCharts => 6,
            Section::Text => 8,
        }
    }

    /// A section can absorb leftover screen height instead of staying at its
    /// minimum.
    pub fn grows(self) -> bool {
        matches!(self, Section::Text)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ModuleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub family: Family,
    pub view: View,
    pub section: Section,
}

/// Registry order is also the CLI/default order and matches the visual layout:
/// graphs first, then the token modules, then the text panels.
pub const MODULES: &[ModuleSpec] = &[
    ModuleSpec {
        id: "memory-graph",
        title: "Memory graph",
        family: Family::Memory,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "swap-graph",
        title: "Swap graph",
        family: Family::Swap,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "disk-graph",
        title: "Disk graph",
        family: Family::Disk,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "cpu-graph",
        title: "CPU graph",
        family: Family::Cpu,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "gpu0-graph",
        title: "GPU0 graph",
        family: Family::Gpu,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "gpu1-graph",
        title: "GPU1 graph",
        family: Family::Gpu,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "gpu2-graph",
        title: "GPU2 graph",
        family: Family::Gpu,
        view: View::Graph,
        section: Section::Graph,
    },
    ModuleSpec {
        id: "token-txt",
        title: "Token rates",
        family: Family::Token,
        view: View::Text,
        section: Section::TokenCards,
    },
    ModuleSpec {
        id: "token-graph",
        title: "Token history",
        family: Family::Token,
        view: View::Graph,
        section: Section::TokenCharts,
    },
    ModuleSpec {
        id: "memory-txt",
        title: "Memory txt",
        family: Family::Memory,
        view: View::Text,
        section: Section::Text,
    },
    ModuleSpec {
        id: "network-txt",
        title: "Network txt",
        family: Family::Network,
        view: View::Text,
        section: Section::Text,
    },
    ModuleSpec {
        id: "disk-txt",
        title: "Disk txt",
        family: Family::Disk,
        view: View::Text,
        section: Section::Text,
    },
    ModuleSpec {
        id: "cpu-txt",
        title: "CPU txt",
        family: Family::Cpu,
        view: View::Text,
        section: Section::Text,
    },
    ModuleSpec {
        id: "gpu-txt",
        title: "GPU txt",
        family: Family::Gpu,
        view: View::Text,
        section: Section::Text,
    },
    ModuleSpec {
        id: "top-txt",
        title: "Top processes txt",
        family: Family::Top,
        view: View::Text,
        section: Section::Text,
    },
];

pub const DEFAULT_MODULE_IDS: &[&str] = &[
    "memory-graph",
    "swap-graph",
    "disk-graph",
    "cpu-graph",
    "gpu0-graph",
    "gpu1-graph",
    "gpu2-graph",
    "token-txt",
    "token-graph",
    "memory-txt",
    "network-txt",
    "disk-txt",
    "cpu-txt",
    "gpu-txt",
    "top-txt",
];

pub fn all() -> &'static [ModuleSpec] {
    MODULES
}

pub fn find(id: &str) -> Option<&'static ModuleSpec> {
    MODULES.iter().find(|module| module.id == id)
}

pub fn default_ids() -> Vec<String> {
    DEFAULT_MODULE_IDS
        .iter()
        .map(|id| (*id).to_string())
        .collect()
}

/// Map a legacy `dashboard.panels` id to the equivalent text module.
/// The old panels were text-only, so they deliberately never map to a graph.
pub fn legacy_panel_id(panel: &str) -> Option<&'static str> {
    match panel {
        "memory" => Some("memory-txt"),
        "network" => Some("network-txt"),
        "disk" => Some("disk-txt"),
        "cpu" => Some("cpu-txt"),
        "gpu" => Some("gpu-txt"),
        "top" => Some("top-txt"),
        _ => None,
    }
}

pub fn modules_from_ids(ids: &[String]) -> Vec<&'static ModuleSpec> {
    let mut seen = HashSet::new();
    let mut modules = Vec::new();
    for id in ids {
        if let Some(module) = find(id) {
            if seen.insert(module.id) {
                modules.push(module);
            }
        }
    }
    modules
}

fn family_from_token(token: &str) -> Option<Family> {
    match token {
        "memory" | "mem" => Some(Family::Memory),
        "swap" => Some(Family::Swap),
        "disk" | "fs" => Some(Family::Disk),
        "cpu" => Some(Family::Cpu),
        "network" | "net" => Some(Family::Network),
        "gpu" => Some(Family::Gpu),
        "top" | "proc" | "processes" => Some(Family::Top),
        "token" | "tokens" | "tps" => Some(Family::Token),
        _ => None,
    }
}

fn view_from_token(token: &str) -> Option<View> {
    match token {
        "graph" => Some(View::Graph),
        "txt" | "text" => Some(View::Text),
        _ => None,
    }
}

/// Parse CLI selectors into a module list.
///
/// - `Ok(None)` means "no selectors were given, use the config".
/// - Selectors are a set filter: `cpu txt memory` and `memory cpu txt` both
///   select the text modules of the cpu and memory families.
pub fn select_modules(selectors: &[String]) -> Result<Option<Vec<&'static ModuleSpec>>, String> {
    if selectors.is_empty() {
        return Ok(None);
    }

    let mut families: Vec<Family> = Vec::new();
    let mut views: Vec<View> = Vec::new();
    for raw in selectors {
        let token = raw.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if let Some(view) = view_from_token(&token) {
            if !views.contains(&view) {
                views.push(view);
            }
            continue;
        }
        if let Some(family) = family_from_token(&token) {
            if !families.contains(&family) {
                families.push(family);
            }
            continue;
        }
        return Err(format!("unknown module selector: {raw}"));
    }

    if families.is_empty() && views.is_empty() {
        return Err("no module selectors given".to_string());
    }

    let selected: Vec<&'static ModuleSpec> = MODULES
        .iter()
        .filter(|module| families.is_empty() || families.contains(&module.family))
        .filter(|module| views.is_empty() || views.contains(&module.view))
        .collect();

    if selected.is_empty() {
        return Err("no modules match the given selectors".to_string());
    }
    Ok(Some(selected))
}

/// Split `count` modules into balanced rows of at most `max_columns` columns.
/// For example 5 modules with 3 columns becomes rows of [2, 2, 1].
pub fn balanced_rows(count: usize, max_columns: usize) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    let columns = count.min(max_columns.max(1));
    let mut rows = count.div_ceil(columns);
    let mut remaining = count;
    let mut out = Vec::with_capacity(rows);
    while rows > 0 {
        let per_row = remaining.div_ceil(rows);
        out.push(per_row);
        remaining -= per_row;
        rows -= 1;
    }
    out
}

/// One horizontal row of modules on the screen.
///
/// The modules of a row are placed side by side, in the configured order, and
/// share the row height. A row that mixes kinds (graphs next to text panels)
/// therefore takes the tallest of its modules.
#[derive(Clone, Debug)]
pub struct ModuleRow {
    pub modules: Vec<&'static ModuleSpec>,
    pub min_height: u16,
}

impl ModuleRow {
    fn new(modules: Vec<&'static ModuleSpec>) -> Self {
        let min_height = modules
            .iter()
            .map(|module| module.section.min_height())
            .max()
            .unwrap_or(0);
        Self {
            modules,
            min_height,
        }
    }

    /// A row that should absorb the leftover screen height.
    pub fn grows(&self) -> bool {
        self.modules
            .iter()
            .any(|module| module.section.grows())
    }
}

/// Build the rows exactly as configured: one entry per screen row, each with a
/// user-chosen list of module ids. Ids are validated against the registry, and
/// a module may only appear once across all rows (first occurrence wins).
pub fn rows_from_config(rows: &[Vec<String>]) -> Vec<ModuleRow> {
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut out = Vec::new();
    for ids in rows {
        let modules: Vec<&'static ModuleSpec> = ids
            .iter()
            .filter_map(|id| find(id))
            .filter(|module| seen.insert(module.id))
            .collect();
        if !modules.is_empty() {
            out.push(ModuleRow::new(modules));
        }
    }
    out
}

/// Group modules into the section-shaped rows used when the layout is not
/// customised: every section becomes one or more rows of at most its own
/// column limit (text panels follow `max_columns`).
pub fn rows_from_sections(
    modules: &[&'static ModuleSpec],
    max_text_columns: usize,
) -> Vec<ModuleRow> {
    let mut rows = Vec::new();
    for section in SECTIONS {
        let list: Vec<&'static ModuleSpec> = modules
            .iter()
            .copied()
            .filter(|module| module.section == *section)
            .collect();
        if list.is_empty() {
            continue;
        }
        let columns = match section {
            Section::Graph => list.len().min(7),
            Section::TokenCards => list.len().min(4),
            Section::TokenCharts => list.len().min(2),
            Section::Text => list.len().min(max_text_columns.max(1)),
        };
        let mut taken = 0usize;
        for count in balanced_rows(list.len(), columns) {
            let chunk = list
                .iter()
                .copied()
                .skip(taken)
                .take(count)
                .collect::<Vec<&'static ModuleSpec>>();
            taken += count;
            rows.push(ModuleRow::new(chunk));
        }
    }
    rows
}

/// Distribute `height` terminal rows over blocks that each need
/// `min_heights[n]` rows.
///
/// Extra space goes to the blocks marked `growable`; when none can grow it is
/// spread evenly. If the space is too small every block is shrunk
/// proportionally, never below one row, so nothing disappears.
pub fn distribute_heights(min_heights: &[u16], growable: &[bool], height: u16) -> Vec<u16> {
    if min_heights.is_empty() {
        return Vec::new();
    }
    let needed: u16 = min_heights
        .iter()
        .fold(0u16, |total, &value| total.saturating_add(value));

    if needed <= height {
        let mut heights: Vec<u16> = min_heights.to_vec();
        let extra = height - needed;
        let growable: Vec<usize> = growable
            .iter()
            .enumerate()
            .filter(|(_, &can_grow)| can_grow)
            .map(|(index, _)| index)
            .collect();
        let targets = if growable.is_empty() {
            (0..heights.len()).collect::<Vec<usize>>()
        } else {
            growable
        };
        let share = extra / targets.len() as u16;
        let rest = extra % targets.len() as u16;
        for (slot, index) in targets.into_iter().enumerate() {
            heights[index] += share + if (slot as u16) < rest { 1 } else { 0 };
        }
        return heights;
    }

    let count = min_heights.len();
    if (height as usize) < count {
        // Not even one line per row: the rows that fit get a line each and the
        // rest are skipped.
        return (0..count)
            .map(|index| if index < height as usize { 1 } else { 0 })
            .collect();
    }

    let mut heights: Vec<u16> = Vec::with_capacity(count);
    let mut used = 0u16;
    for (index, &minimum) in min_heights.iter().enumerate() {
        let scaled = (minimum as u32 * height as u32 / needed as u32).max(1) as u16;
        let owed = (count - index - 1) as u16;
        let room = (height - used) - owed;
        let taken = scaled.min(room);
        heights.push(taken);
        used += taken;
    }
    if used < height {
        let last = heights.len() - 1;
        heights[last] += height - used;
    }
    heights
}

/// Vertical heights for the dashboard rows given the available screen height.
pub fn row_heights(rows: &[ModuleRow], height: u16) -> Vec<u16> {
    distribute_heights(
        &rows.iter().map(|row| row.min_height).collect::<Vec<u16>>(),
        &rows.iter().map(|row| row.grows()).collect::<Vec<bool>>(),
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(modules: &[&'static ModuleSpec]) -> Vec<&'static str> {
        modules.iter().map(|module| module.id).collect()
    }

    fn select(tokens: &[&str]) -> Vec<&'static str> {
        let selectors: Vec<String> = tokens.iter().map(|token| (*token).to_string()).collect();
        ids(&select_modules(&selectors).unwrap().unwrap())
    }

    #[test]
    fn module_ids_are_unique() {
        let mut seen = HashSet::new();
        for module in MODULES {
            assert!(seen.insert(module.id), "duplicate module id {}", module.id);
        }
    }

    #[test]
    fn default_ids_all_resolve() {
        for id in DEFAULT_MODULE_IDS {
            assert!(find(id).is_some(), "unknown default module {id}");
        }
    }

    #[test]
    fn no_selectors_means_config() {
        assert!(select_modules(&[]).unwrap().is_none());
    }

    #[test]
    fn family_selects_graph_and_text() {
        assert_eq!(select(&["cpu"]), vec!["cpu-graph", "cpu-txt"]);
        assert_eq!(select(&["memory"]), vec!["memory-graph", "memory-txt"]);
    }

    #[test]
    fn view_filters_family() {
        assert_eq!(select(&["cpu", "txt"]), vec!["cpu-txt"]);
        assert_eq!(select(&["cpu", "text"]), vec!["cpu-txt"]);
        assert_eq!(select(&["cpu", "graph"]), vec!["cpu-graph"]);
    }

    #[test]
    fn token_family() {
        assert_eq!(select(&["token"]), vec!["token-txt", "token-graph"]);
        assert_eq!(select(&["tokens"]), vec!["token-txt", "token-graph"]);
        assert_eq!(select(&["token", "txt"]), vec!["token-txt"]);
        assert_eq!(select(&["token", "graph"]), vec!["token-graph"]);
    }

    #[test]
    fn view_only_selectors() {
        assert_eq!(
            select(&["txt"]),
            vec![
                "token-txt",
                "memory-txt",
                "network-txt",
                "disk-txt",
                "cpu-txt",
                "gpu-txt",
                "top-txt",
            ]
        );
        assert_eq!(
            select(&["graph"]),
            vec![
                "memory-graph",
                "swap-graph",
                "disk-graph",
                "cpu-graph",
                "gpu0-graph",
                "gpu1-graph",
                "gpu2-graph",
                "token-graph",
            ]
        );
    }

    #[test]
    fn gpu_family_has_graphs_and_text() {
        assert_eq!(
            select(&["gpu"]),
            vec![
                "gpu0-graph",
                "gpu1-graph",
                "gpu2-graph",
                "gpu-txt"
            ]
        );
        assert_eq!(
            select(&["gpu", "graph"]),
            vec!["gpu0-graph", "gpu1-graph", "gpu2-graph"]
        );
        assert_eq!(select(&["gpu", "txt"]), vec!["gpu-txt"]);
    }

    #[test]
    fn selector_order_does_not_matter() {
        assert_eq!(
            select(&["cpu", "memory", "txt"]),
            select(&["txt", "memory", "cpu"])
        );
        assert_eq!(select(&["cpu", "memory", "txt"]), vec!["memory-txt", "cpu-txt"]);
    }

    #[test]
    fn aliases_work() {
        assert_eq!(select(&["mem"]), select(&["memory"]));
        assert_eq!(select(&["net"]), select(&["network"]));
        assert_eq!(select(&["processes"]), select(&["top"]));
        assert_eq!(select(&["fs"]), select(&["disk"]));
        assert_eq!(select(&["tps"]), select(&["token"]));
    }

    #[test]
    fn duplicates_are_ignored() {
        assert_eq!(select(&["cpu", "cpu", "txt", "text"]), vec!["cpu-txt"]);
    }

    #[test]
    fn unknown_selector_is_an_error() {
        let selectors = vec!["not-a-module".to_string()];
        assert!(select_modules(&selectors).is_err());
    }

    #[test]
    fn legacy_panels_map_to_text_modules() {
        assert_eq!(legacy_panel_id("memory"), Some("memory-txt"));
        assert_eq!(legacy_panel_id("cpu"), Some("cpu-txt"));
        assert_eq!(legacy_panel_id("gpu"), Some("gpu-txt"));
        assert_eq!(legacy_panel_id("nope"), None);
    }

    #[test]
    fn balanced_rows_split_evenly() {
        assert_eq!(balanced_rows(4, 3), vec![2, 2]);
        assert_eq!(balanced_rows(5, 3), vec![3, 2]);
        assert_eq!(balanced_rows(7, 3), vec![3, 2, 2]);
        assert_eq!(balanced_rows(1, 3), vec![1]);
        assert_eq!(balanced_rows(0, 3), Vec::<usize>::new());
    }

    fn ids_in(rows: &[ModuleRow]) -> Vec<Vec<&'static str>> {
        rows.iter()
            .map(|row| row.modules.iter().map(|module| module.id).collect())
            .collect()
    }

    fn config_rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|id| (*id).to_string()).collect())
            .collect()
    }

    #[test]
    fn configured_rows_keep_their_order() {
        let rows = rows_from_config(&config_rows(&[
            &["cpu-graph", "gpu0-graph", "memory-txt"],
            &["token-txt"],
            &["disk-txt", "top-txt"],
        ]));
        assert_eq!(
            ids_in(&rows),
            vec![
                vec!["cpu-graph", "gpu0-graph", "memory-txt"],
                vec!["token-txt"],
                vec!["disk-txt", "top-txt"],
            ]
        );
    }

    #[test]
    fn configured_rows_drop_unknown_ids_and_repeats() {
        let rows = rows_from_config(&config_rows(&[
            &["cpu-graph", "does-not-exist", "cpu-graph"],
            &["ghost"],
            &[],
            &["cpu-txt"],
        ]));
        assert_eq!(ids_in(&rows), vec![vec!["cpu-graph"], vec!["cpu-txt"]]);
    }

    #[test]
    fn a_mixed_row_needs_the_tallest_module() {
        let rows = rows_from_config(&config_rows(&[&["cpu-graph", "memory-txt"]]));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].min_height, Section::Text.min_height());
        assert!(rows[0].grows());

        // The row height is the tallest module in it: a graph sharing a row
        // with the token cards keeps the 5 rows a gauge needs.
        let rows = rows_from_config(&config_rows(&[&["cpu-graph", "token-txt"]]));
        assert_eq!(rows[0].min_height, Section::Graph.min_height());
        assert!(!rows[0].grows());
    }

    #[test]
    fn derived_rows_group_by_section() {
        let modules = modules_from_ids(&default_ids());
        let rows = rows_from_sections(&modules, 3);
        assert_eq!(
            ids_in(&rows),
            vec![
                vec![
                    "memory-graph",
                    "swap-graph",
                    "disk-graph",
                    "cpu-graph",
                    "gpu0-graph",
                    "gpu1-graph",
                    "gpu2-graph",
                ],
                vec!["token-txt"],
                vec!["token-graph"],
                vec!["memory-txt", "network-txt", "disk-txt"],
                vec!["cpu-txt", "gpu-txt", "top-txt"],
            ]
        );
    }

    #[test]
    fn derived_rows_follow_max_columns() {
        let ids: Vec<String> = ["memory-txt", "network-txt", "disk-txt", "cpu-txt"]
            .iter()
            .map(|id| (*id).to_string())
            .collect();
        let modules = modules_from_ids(&ids);
        assert_eq!(ids_in(&rows_from_sections(&modules, 2)).len(), 2);
        assert_eq!(ids_in(&rows_from_sections(&modules, 4)).len(), 1);
    }

    #[test]
    fn extra_height_goes_to_the_text_rows() {
        let rows = rows_from_config(&config_rows(&[
            &["cpu-graph"],
            &["token-txt"],
            &["token-graph"],
            &["cpu-txt", "memory-txt"],
        ]));
        // 5 + 4 + 6 + 8 = 23 needed, 31 available: the text row absorbs 8.
        assert_eq!(row_heights(&rows, 31), vec![5, 4, 6, 16]);
        // Too small for the minimums: every row shrinks but none vanishes.
        let heights = row_heights(&rows, 12);
        assert_eq!(heights.iter().sum::<u16>(), 12);
        assert!(heights.iter().all(|&value| value >= 1));

        // Without a text row nothing can grow, so the slack is spread evenly.
        let graphs = rows_from_config(&config_rows(&[&["cpu-graph"], &["gpu0-graph"]]));
        assert_eq!(row_heights(&graphs, 14), vec![7, 7]);
    }

    #[test]
    fn heights_cover_the_available_area_exactly() {
        for height in 1..60u16 {
            let rows = rows_from_config(&config_rows(&[&["cpu-graph"], &["cpu-txt"]]));
            assert_eq!(row_heights(&rows, height).iter().sum::<u16>(), height);
        }
        assert!(row_heights(&[], 20).is_empty());
    }
}
