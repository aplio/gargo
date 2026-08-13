use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::{collections::HashMap, fs, io, path::PathBuf};

pub const DEFAULT_LSP_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub debug: bool,
    pub debug_log_path: PathBuf,
    #[serde(alias = "show_line_numbers", alias = "line_numbers")]
    pub show_line_number: bool,
    #[serde(alias = "line_number_min_width")]
    pub line_number_width: usize,
    pub tab_width: usize,
    /// Soft-wrap long lines in the terminal editor. On by default; set to
    /// false to scroll long lines horizontally instead. Toggle at runtime from
    /// the command palette ("Enable/Disable Line Wrap").
    #[serde(alias = "line_wrap", alias = "soft_wrap")]
    pub wrap: bool,
    pub horizontal_scroll_margin: usize,
    pub plugins: PluginsConfig,
    pub lsp: LspConfig,
    pub plugin: PluginConfig,
    pub git: GitConfig,
    pub performance: PerformanceConfig,
    pub theme: ThemeConfig,
    pub ui: UiConfig,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PluginsConfig {
    pub enabled: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct LspConfig {
    /// Format a file-backed buffer through its first capable language server
    /// before writing it to disk. Disabled by default so saving never starts
    /// an external process unless the user opts in.
    #[serde(alias = "format-on-save")]
    pub format_on_save: bool,
    pub servers: Vec<LspServerConfig>,
    /// Optional metadata overrides for statically linked languages. Unknown
    /// IDs are ignored because grammars cannot be loaded dynamically yet.
    pub languages: Vec<LspLanguageConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(default)]
pub struct LspLanguageConfig {
    /// Stable `LanguageDef.id` (for example `jsx` or `java`).
    pub id: String,
    /// Override for the wire `TextDocumentItem.languageId`.
    #[serde(alias = "language-id")]
    pub language_id: Option<String>,
    /// Override the marker list used for per-document root selection.
    pub roots: Option<Vec<String>>,
    /// Ordered server IDs. `None` uses declaration order from `servers`;
    /// an explicit empty list disables LSP for this language.
    #[serde(alias = "language-servers")]
    pub language_servers: Option<Vec<LspLanguageServerRef>>,
}

/// A language-server entry accepts both Gargo's original string form and the
/// structured Helix form used to delegate features between multiple servers.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum LspLanguageServerRef {
    Name(String),
    Features(LspLanguageServerFeatures),
}

impl LspLanguageServerRef {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Features(features) => &features.name,
        }
    }

    pub fn only_features(&self) -> Option<&[String]> {
        match self {
            Self::Name(_) => None,
            Self::Features(features) => features.only_features.as_deref(),
        }
    }

    pub fn except_features(&self) -> Option<&[String]> {
        match self {
            Self::Name(_) => None,
            Self::Features(features) => features.except_features.as_deref(),
        }
    }
}

impl From<String> for LspLanguageServerRef {
    fn from(name: String) -> Self {
        Self::Name(name)
    }
}

impl From<&str> for LspLanguageServerRef {
    fn from(name: &str) -> Self {
        Self::Name(name.to_string())
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct LspLanguageServerFeatures {
    pub name: String,
    /// When non-empty, every feature not named here is disabled. Like Helix,
    /// an omitted or explicit empty list leaves all features enabled.
    #[serde(default, alias = "only_features")]
    pub only_features: Option<Vec<String>>,
    /// Features named here are disabled. If both lists are present, exclusion
    /// wins after applying the allow-list, which is deterministic and safe.
    #[serde(default, alias = "except_features")]
    pub except_features: Option<Vec<String>>,
}

/// User-owned `~/.config/gargo/languages.toml` overlay. It deliberately has
/// no project-local counterpart: accepting command/env overrides from a
/// repository would execute untrusted code merely by opening that repository.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct LspCatalogOverrides {
    servers: Vec<LspServerConfig>,
    languages: Vec<LspLanguageConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct LspServerConfig {
    pub id: String,
    pub command: String,
    pub args: Vec<String>,
    pub languages: Vec<String>,
    pub root: String,
    /// Options included in the LSP `initialize` request. `config` is accepted
    /// as a compatibility alias matching Helix's language-server schema.
    #[serde(alias = "config", alias = "initialization-options")]
    pub initialization_options: Value,
    /// Environment variables added to the language-server child process.
    pub environment: HashMap<String, String>,
    /// Per-request timeout used by the LSP client.
    #[serde(alias = "timeout-secs")]
    pub timeout_secs: u64,
    /// Marker names that must be present in the resolved server root before the
    /// server may start.
    #[serde(alias = "required-root-patterns")]
    pub required_root_patterns: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct PluginConfig {
    // `github_*` aliases keep configs written before the gargo_* rename working.
    #[serde(alias = "github_server")]
    pub gargo_server: PluginGargoServerConfig,
    pub diff_ui: PluginDiffUiConfig,
    #[serde(alias = "github_preview")]
    pub gargo_preview: PluginGargoPreviewConfig,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PluginGargoServerConfig {
    pub auto_open_browser: bool,
    /// Host/IP the server binds to. Defaults to `127.0.0.1` (localhost only);
    /// set to `0.0.0.0` to accept connections from other machines.
    pub host: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PluginDiffUiConfig {
    pub auto_open_browser: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PluginGargoPreviewConfig {
    pub auto_open_browser: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct GitConfig {
    pub gutter_debounce_high_priority_ms: u64,
    pub gutter_debounce_normal_ms: u64,
    pub git_view_diff_cache_max_entries: usize,
    pub git_view_diff_prefetch_radius: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct UiConfig {
    pub popup_width_percent: u8,
    pub popup_height_percent: u8,
    /// When true, the branch-compare sidebar preview opens in split
    /// (side-by-side before/after) mode instead of the inline gutter view.
    /// Toggle at runtime with `s` in the sidebar or the
    /// "Toggle Split Diff Preview" palette command.
    pub branch_compare_split_preview: bool,
    /// Show dotfiles (`.github/`, `.env`, …) in the file tree and the file
    /// pickers. `.git` itself stays hidden either way. Toggle at runtime with
    /// `.` in the sidebar or the "Toggle Hidden Files" palette command.
    pub show_dotfiles: bool,
    /// Hide files git ignores from the file tree. Independent of
    /// `show_dotfiles` — "hidden" and "ignored" are different ideas, and a
    /// `.gitignore`d `build/` is not a dotfile. Off by default; the file
    /// pickers already skip ignored files because their list comes from git.
    pub respect_gitignore: bool,
}

#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct PerformanceConfig {
    pub file_index: PerformanceFileIndexConfig,
    pub lsp: PerformanceLspConfig,
}

#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct PerformanceFileIndexConfig {
    pub mode: FileIndexMode,
}

#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct PerformanceLspConfig {
    pub start_mode: LspStartMode,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileIndexMode {
    Eager,
    #[default]
    Lazy,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LspStartMode {
    Eager,
    #[default]
    OnDemand,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub preset: String,
    /// Follow the OS light/dark setting, switching between `preset_dark` and
    /// `preset_light`. While on, `preset` above is not used. Off by default:
    /// polling the OS is only worth doing for people who asked for it.
    pub follow_os_appearance: bool,
    pub preset_dark: String,
    pub preset_light: String,
    pub captures: HashMap<String, ThemeCaptureConfig>,
    pub ui: ThemeUiConfig,
    /// Coloring for the browser editor (`gargo server`). The terminal UI uses
    /// `preset`/`captures` above; the web editor renders in a browser with its
    /// own light/dark palettes and chrome, configured here.
    pub editor: ThemeEditorConfig,
}

/// Theme for the browser editor served by `gargo server`. Mirrors the terminal
/// theme in spirit (a preset plus per-scope overrides) but carries web-specific
/// chrome colors (background, gutter, selection, …) and uses CSS colors so it
/// can target a browser. Defaults to a light palette; set `preset = "dark"` for
/// the VSCode-dark palette.
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ThemeEditorConfig {
    /// `"light"` (default) or `"dark"`. Selects the built-in base palette.
    pub preset: Option<String>,
    /// Editor background.
    pub bg: Option<String>,
    /// Default foreground (text without a more specific token color).
    pub fg: Option<String>,
    /// Line-number gutter color.
    pub gutter: Option<String>,
    /// Caret color.
    pub caret: Option<String>,
    /// Selection / current-search-match background.
    pub selection: Option<String>,
    /// Status bar background.
    pub status_bg: Option<String>,
    /// Git change-gutter bar colors.
    pub git_added: Option<String>,
    pub git_modified: Option<String>,
    pub git_deleted: Option<String>,
    /// Per-scope syntax color overrides (e.g. `keyword`, `string`). Each value
    /// is a CSS color (`#rrggbb` or a named color); `bold`/`italic` optional.
    pub tokens: HashMap<String, ThemeCaptureConfig>,
    /// Soft-wrap long lines by default in the browser editor. When false
    /// (default) lines scroll horizontally; a per-tab toggle (Alt+Z) overrides
    /// this and is remembered in the browser.
    pub wrap: bool,
}

#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ThemeCaptureConfig {
    pub fg: Option<String>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
}

/// Per-role overrides for UI chrome (`[theme.ui]`). Every value is a color:
/// `#rrggbb` or an ANSI name (`cyan`, `dark_grey`, …). Anything left out keeps
/// the preset's value.
///
/// Roles that are a relationship between others — panel borders, the sidebar
/// surface, the muted gutter bars — are computed from these and are
/// deliberately not settable: a theme that spells them out drifts out of step
/// with itself the moment one of its inputs changes.
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ThemeUiConfig {
    /// Kept from the first version of this table, when it only held these two.
    pub markdown_link_hover_bg: Option<String>,
    pub markdown_link_hover_selected_bg: Option<String>,

    pub bg: Option<String>,
    pub panel_bg: Option<String>,
    pub text: Option<String>,
    pub dim: Option<String>,
    pub faint: Option<String>,
    pub accent: Option<String>,
    pub selected_bg: Option<String>,
    pub selected_fg: Option<String>,
    pub folder: Option<String>,
    pub dirty: Option<String>,

    pub status_bg: Option<String>,
    pub status_fg: Option<String>,
    pub mode_fg: Option<String>,
    pub mode_normal: Option<String>,
    pub mode_insert: Option<String>,
    pub mode_visual: Option<String>,

    pub error: Option<String>,
    pub warning: Option<String>,
    pub info: Option<String>,

    pub git_added: Option<String>,
    pub git_modified: Option<String>,
    pub git_deleted: Option<String>,
    pub git_untracked: Option<String>,
    pub git_conflict: Option<String>,

    pub diff_add_bg: Option<String>,
    pub diff_del_bg: Option<String>,

    pub search_current_bg: Option<String>,
    pub search_current_fg: Option<String>,
    pub search_other_bg: Option<String>,
}

impl Default for PluginDiffUiConfig {
    fn default() -> Self {
        Self {
            auto_open_browser: true,
        }
    }
}

impl Default for PluginGargoServerConfig {
    fn default() -> Self {
        Self {
            auto_open_browser: true,
            host: "127.0.0.1".to_string(),
        }
    }
}

impl Default for PluginGargoPreviewConfig {
    fn default() -> Self {
        Self {
            auto_open_browser: true,
        }
    }
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            gutter_debounce_high_priority_ms: 1,
            gutter_debounce_normal_ms: 96,
            git_view_diff_cache_max_entries: 64,
            git_view_diff_prefetch_radius: 1,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            popup_width_percent: 95,
            popup_height_percent: 90,
            branch_compare_split_preview: false,
            show_dotfiles: true,
            respect_gitignore: false,
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            follow_os_appearance: false,
            preset_dark: "gargo_dark".to_string(),
            preset_light: "gargo_light".to_string(),
            preset: "ansi_dark".to_string(),
            captures: HashMap::new(),
            ui: ThemeUiConfig::default(),
            editor: ThemeEditorConfig::default(),
        }
    }
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: vec!["lsp".to_string(), "gargo_server".to_string()],
        }
    }
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            format_on_save: false,
            servers: vec![
                LspServerConfig {
                    id: "marksman".to_string(),
                    command: "marksman".to_string(),
                    args: vec!["server".to_string()],
                    languages: vec!["markdown".to_string()],
                    root: "project".to_string(),
                    initialization_options: json!({}),
                    environment: HashMap::new(),
                    timeout_secs: DEFAULT_LSP_TIMEOUT_SECS,
                    required_root_patterns: Vec::new(),
                },
                LspServerConfig {
                    id: "rust-analyzer".to_string(),
                    command: "rust-analyzer".to_string(),
                    args: Vec::new(),
                    languages: vec!["rust".to_string()],
                    root: "project".to_string(),
                    initialization_options: json!({}),
                    environment: HashMap::new(),
                    timeout_secs: DEFAULT_LSP_TIMEOUT_SECS,
                    required_root_patterns: Vec::new(),
                },
                LspServerConfig {
                    id: "typescript-language-server".to_string(),
                    command: "typescript-language-server".to_string(),
                    args: vec!["--stdio".to_string()],
                    languages: vec![
                        "javascript".to_string(),
                        "jsx".to_string(),
                        "typescript".to_string(),
                        "tsx".to_string(),
                    ],
                    root: "project".to_string(),
                    initialization_options: json!({ "hostInfo": "gargo" }),
                    environment: HashMap::new(),
                    timeout_secs: DEFAULT_LSP_TIMEOUT_SECS,
                    required_root_patterns: Vec::new(),
                },
                LspServerConfig {
                    id: "jdtls".to_string(),
                    command: "jdtls".to_string(),
                    args: Vec::new(),
                    languages: vec!["java".to_string()],
                    root: "project".to_string(),
                    initialization_options: json!({}),
                    environment: HashMap::new(),
                    timeout_secs: DEFAULT_LSP_TIMEOUT_SECS,
                    required_root_patterns: Vec::new(),
                },
            ],
            languages: Vec::new(),
        }
    }
}

impl Default for LspServerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            command: String::new(),
            args: Vec::new(),
            languages: Vec::new(),
            root: "project".to_string(),
            initialization_options: json!({}),
            environment: HashMap::new(),
            timeout_secs: DEFAULT_LSP_TIMEOUT_SECS,
            required_root_patterns: Vec::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            debug: false,
            debug_log_path: PathBuf::from("/tmp/gargo.log"),
            show_line_number: true,
            line_number_width: 5,
            tab_width: 4,
            wrap: true,
            horizontal_scroll_margin: 5,
            plugins: PluginsConfig::default(),
            lsp: LspConfig::default(),
            plugin: PluginConfig::default(),
            git: GitConfig::default(),
            performance: PerformanceConfig::default(),
            theme: ThemeConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
        })
}

fn load_toml_with_default<T>(path: &Path) -> io::Result<T>
where
    T: DeserializeOwned + Default,
{
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(err) => return Err(err),
    };

    toml::from_str::<T>(&content).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed parsing config {}: {err}", path.display()),
        )
    })
}

pub fn app_config_dir() -> PathBuf {
    config_home().join("gargo")
}

pub fn app_data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("share")
        })
        .join("gargo")
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        Some(app_config_dir().join("config.toml"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let mut config: Self = load_toml_with_default(&path).unwrap_or_default();
        let catalog_path = app_config_dir().join("languages.toml");
        if let Ok(catalog) = load_toml_with_default::<LspCatalogOverrides>(&catalog_path) {
            merge_lsp_catalog(&mut config.lsp, catalog);
        }
        config.plugins.enabled = config.plugins.normalized_enabled();
        config
    }
}

fn merge_lsp_catalog(target: &mut LspConfig, overlay: LspCatalogOverrides) {
    for server in overlay.servers {
        if let Some(index) = target
            .servers
            .iter()
            .position(|existing| existing.id.eq_ignore_ascii_case(&server.id))
        {
            target.servers[index] = server;
        } else {
            target.servers.push(server);
        }
    }
    for language in overlay.languages {
        if let Some(index) = target
            .languages
            .iter()
            .position(|existing| existing.id.eq_ignore_ascii_case(&language.id))
        {
            target.languages[index] = language;
        } else {
            target.languages.push(language);
        }
    }
}

impl PluginsConfig {
    pub fn normalized_enabled(&self) -> Vec<String> {
        let mut out = Vec::new();
        for id in &self.enabled {
            let normalized = match id.as_str() {
                // Legacy ids (pre gargo_* rename, plus the old split plugins)
                // all collapse onto the unified gargo server.
                "diff_ui" | "gargo_preview" | "github_preview" | "github_server" => "gargo_server",
                other => other,
            };
            if !out.iter().any(|existing| existing == normalized) {
                out.push(normalized.to_string());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_values() {
        let cfg = Config::default();
        assert!(!cfg.debug);
        assert_eq!(cfg.debug_log_path, PathBuf::from("/tmp/gargo.log"));
        assert_eq!(cfg.line_number_width, 5);
        assert!(cfg.wrap);
        assert_eq!(cfg.horizontal_scroll_margin, 5);
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.performance.file_index.mode, FileIndexMode::Lazy);
        assert_eq!(cfg.performance.lsp.start_mode, LspStartMode::OnDemand);
        assert!(!cfg.lsp.format_on_save);
        let typescript = cfg
            .lsp
            .servers
            .iter()
            .find(|server| server.id == "typescript-language-server")
            .expect("default TypeScript server");
        assert_eq!(typescript.command, "typescript-language-server");
        assert_eq!(typescript.args, ["--stdio"]);
        assert_eq!(
            typescript.languages,
            ["javascript", "jsx", "typescript", "tsx"]
        );
        assert_eq!(typescript.initialization_options["hostInfo"], "gargo");
        assert_eq!(typescript.timeout_secs, DEFAULT_LSP_TIMEOUT_SECS);
        let java = cfg
            .lsp
            .servers
            .iter()
            .find(|server| server.id == "jdtls")
            .expect("default Java server");
        assert_eq!(java.command, "jdtls");
        assert_eq!(java.languages, ["java"]);
        assert_eq!(cfg.theme.preset, "ansi_dark");
        assert!(cfg.theme.captures.is_empty());
        assert_eq!(cfg.theme.ui.markdown_link_hover_bg, None);
        assert_eq!(cfg.theme.ui.markdown_link_hover_selected_bg, None);
    }

    #[test]
    fn format_on_save_is_an_explicit_opt_in_with_helix_style_alias() {
        let defaulted: Config = toml::from_str("[lsp]\n").unwrap();
        assert!(!defaulted.lsp.format_on_save);

        let snake_case: Config = toml::from_str("[lsp]\nformat_on_save = true\n").unwrap();
        assert!(snake_case.lsp.format_on_save);

        let kebab_case: Config = toml::from_str("[lsp]\nformat-on-save = true\n").unwrap();
        assert!(kebab_case.lsp.format_on_save);
    }

    #[test]
    fn test_full_toml() {
        let toml_str = r#"
debug = true
debug_log_path = "/var/log/gargo.log"
show_line_number = false
[plugins]
enabled = ["diff_ui"]

[[lsp.servers]]
id = "marksman"
command = "/opt/marksman"
args = ["server"]
languages = ["markdown"]
root = "project"

[theme]
preset = "ansi_light"

[performance.file_index]
mode = "eager"

[performance.lsp]
start_mode = "eager"

[theme.captures]
"keyword" = { fg = "red", bold = false }

[theme.ui]
markdown_link_hover_bg = "dark_grey"
markdown_link_hover_selected_bg = "grey"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(cfg.debug);
        assert_eq!(cfg.debug_log_path, PathBuf::from("/var/log/gargo.log"));
        assert!(!cfg.show_line_number);
        assert_eq!(cfg.horizontal_scroll_margin, 5);
        assert_eq!(cfg.plugins.enabled, vec!["diff_ui"]);
        assert_eq!(cfg.lsp.servers.len(), 1);
        assert_eq!(cfg.lsp.servers[0].command, "/opt/marksman");
        assert_eq!(cfg.lsp.servers[0].initialization_options, json!({}));
        assert!(cfg.lsp.servers[0].environment.is_empty());
        assert_eq!(cfg.lsp.servers[0].timeout_secs, DEFAULT_LSP_TIMEOUT_SECS);
        assert!(cfg.lsp.servers[0].required_root_patterns.is_empty());
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.performance.file_index.mode, FileIndexMode::Eager);
        assert_eq!(cfg.performance.lsp.start_mode, LspStartMode::Eager);
        assert_eq!(cfg.theme.preset, "ansi_light");
        assert_eq!(cfg.theme.captures["keyword"].fg.as_deref(), Some("red"));
        assert_eq!(cfg.theme.captures["keyword"].bold, Some(false));
        assert_eq!(
            cfg.theme.ui.markdown_link_hover_bg.as_deref(),
            Some("dark_grey")
        );
        assert_eq!(
            cfg.theme.ui.markdown_link_hover_selected_bg.as_deref(),
            Some("grey")
        );
    }

    #[test]
    fn lsp_server_extended_options_and_config_alias_parse() {
        let toml_str = r#"
[[lsp.servers]]
id = "typescript-language-server"
command = "typescript-language-server"
args = ["--stdio"]
languages = ["javascript", "jsx", "typescript", "tsx"]
root = "project"
config = { hostInfo = "custom-client", nested = { enabled = true } }
environment = { NODE_OPTIONS = "--max-old-space-size=4096" }
timeout_secs = 45
required_root_patterns = ["package.json", "tsconfig.json"]
"#;

        let cfg: Config = toml::from_str(toml_str).unwrap();
        let server = &cfg.lsp.servers[0];
        assert_eq!(server.initialization_options["hostInfo"], "custom-client");
        assert_eq!(server.initialization_options["nested"]["enabled"], true);
        assert_eq!(
            server.environment.get("NODE_OPTIONS").map(String::as_str),
            Some("--max-old-space-size=4096")
        );
        assert_eq!(server.timeout_secs, 45);
        assert_eq!(
            server.required_root_patterns,
            ["package.json", "tsconfig.json"]
        );
    }

    #[test]
    fn lsp_language_metadata_override_parses_with_order_and_aliases() {
        let config: Config = toml::from_str(
            r#"
[lsp]

[[lsp.languages]]
id = "tsx"
language-id = "custom-typescriptreact"
roots = ["workspace.json", "tsconfig.json"]
language-servers = ["eslint", "typescript-language-server"]

[[lsp.languages]]
id = "java"
language_servers = []
"#,
        )
        .expect("language override config");

        assert_eq!(config.lsp.languages.len(), 2);
        let tsx = &config.lsp.languages[0];
        assert_eq!(tsx.id, "tsx");
        assert_eq!(tsx.language_id.as_deref(), Some("custom-typescriptreact"));
        assert_eq!(
            tsx.roots.as_deref(),
            Some(["workspace.json".to_string(), "tsconfig.json".to_string()].as_slice())
        );
        assert_eq!(
            tsx.language_servers.as_ref().map(|servers| servers
                .iter()
                .map(LspLanguageServerRef::name)
                .collect::<Vec<_>>()),
            Some(["eslint", "typescript-language-server"].to_vec())
        );
        assert!(
            config.lsp.languages[1]
                .language_servers
                .as_ref()
                .is_some_and(Vec::is_empty)
        );
    }

    #[test]
    fn lsp_language_servers_accept_helix_feature_filters_and_string_entries() {
        let config: Config = toml::from_str(
            r#"
[[lsp.languages]]
id = "typescript"
language-servers = [
  "typescript-language-server",
  { name = "eslint", only-features = ["diagnostics", "code-action"] },
  { name = "prettier", except-features = ["diagnostics", "hover"] },
  { name = "combined", only_features = ["format", "hover"], except_features = ["hover"] },
]
"#,
        )
        .expect("mixed language server entries");

        let servers = config.lsp.languages[0]
            .language_servers
            .as_ref()
            .expect("server list");
        assert!(matches!(
            &servers[0],
            LspLanguageServerRef::Name(name) if name == "typescript-language-server"
        ));
        assert_eq!(servers[1].name(), "eslint");
        assert_eq!(
            servers[1].only_features(),
            Some(["diagnostics".to_string(), "code-action".to_string()].as_slice())
        );
        assert_eq!(servers[1].except_features(), None);
        assert_eq!(
            servers[2].except_features(),
            Some(["diagnostics".to_string(), "hover".to_string()].as_slice())
        );
        assert_eq!(
            servers[3].only_features(),
            Some(["format".to_string(), "hover".to_string()].as_slice())
        );
        assert_eq!(
            servers[3].except_features(),
            Some(["hover".to_string()].as_slice())
        );
    }

    #[test]
    fn user_language_catalog_merges_by_id_without_reordering_builtins() {
        let mut target = LspConfig::default();
        let typescript_index = target
            .servers
            .iter()
            .position(|server| server.id == "typescript-language-server")
            .unwrap();
        let overlay: LspCatalogOverrides = toml::from_str(
            r#"
[[servers]]
id = "typescript-language-server"
command = "/opt/ts-ls"
args = ["--stdio"]
languages = ["javascript", "jsx", "typescript", "tsx"]

[[servers]]
id = "eslint"
command = "vscode-eslint-language-server"
args = ["--stdio"]
languages = ["javascript", "jsx", "typescript", "tsx"]

[[languages]]
id = "typescript"
language-servers = ["eslint", "typescript-language-server"]
"#,
        )
        .expect("catalog overlay");

        merge_lsp_catalog(&mut target, overlay);

        assert_eq!(target.servers[typescript_index].command, "/opt/ts-ls");
        assert_eq!(target.servers.last().unwrap().id, "eslint");
        assert_eq!(target.languages.len(), 1);
        assert_eq!(
            target.languages[0]
                .language_servers
                .as_ref()
                .map(|servers| servers
                    .iter()
                    .map(LspLanguageServerRef::name)
                    .collect::<Vec<_>>()),
            Some(["eslint", "typescript-language-server"].to_vec())
        );
    }

    #[test]
    fn test_partial_toml() {
        let toml_str = r#"debug = true"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(cfg.debug);
        assert_eq!(cfg.debug_log_path, PathBuf::from("/tmp/gargo.log"));
        assert!(!cfg.plugins.enabled.is_empty());
        assert_eq!(cfg.lsp.servers[0].command, "marksman");
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.performance.file_index.mode, FileIndexMode::Lazy);
        assert_eq!(cfg.performance.lsp.start_mode, LspStartMode::OnDemand);
        assert_eq!(cfg.theme.preset, "ansi_dark");
        assert!(cfg.theme.captures.is_empty());
        assert_eq!(cfg.theme.ui.markdown_link_hover_bg, None);
        assert_eq!(cfg.theme.ui.markdown_link_hover_selected_bg, None);
    }

    #[test]
    fn test_empty_string() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(!cfg.debug);
        assert_eq!(cfg.debug_log_path, PathBuf::from("/tmp/gargo.log"));
        assert!(!cfg.plugins.enabled.is_empty());
        assert_eq!(cfg.lsp.servers[0].command, "marksman");
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.performance.file_index.mode, FileIndexMode::Lazy);
        assert_eq!(cfg.performance.lsp.start_mode, LspStartMode::OnDemand);
        assert_eq!(cfg.theme.preset, "ansi_dark");
        assert!(cfg.theme.captures.is_empty());
        assert_eq!(cfg.theme.ui.markdown_link_hover_bg, None);
        assert_eq!(cfg.theme.ui.markdown_link_hover_selected_bg, None);
    }

    #[test]
    fn test_load_returns_config() {
        let cfg = Config::load();
        // Should not panic regardless of whether the file exists
        let _ = cfg.debug;
        let _ = cfg.debug_log_path;
    }

    #[test]
    fn test_default_config_serializes_to_toml() {
        let cfg = Config::default();
        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();

        assert_eq!(parsed.tab_width, 4);
        assert_eq!(parsed.horizontal_scroll_margin, 5);
        assert!(parsed.show_line_number);
        assert_eq!(
            parsed.plugin.gargo_server.auto_open_browser,
            cfg.plugin.gargo_server.auto_open_browser
        );
        assert_eq!(parsed.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(parsed.performance.file_index.mode, FileIndexMode::Lazy);
        assert_eq!(parsed.performance.lsp.start_mode, LspStartMode::OnDemand);
        assert_eq!(parsed.git.gutter_debounce_normal_ms, 96);
        assert_eq!(parsed.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(parsed.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(parsed.theme.preset, "ansi_dark");
        assert!(parsed.theme.captures.is_empty());
        assert_eq!(parsed.theme.ui.markdown_link_hover_bg, None);
        assert_eq!(parsed.theme.ui.markdown_link_hover_selected_bg, None);
    }

    #[test]
    fn test_partial_config_roundtrip_fills_missing_with_defaults() {
        let toml_str = r#"
tab_width = 2
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        let out = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&out).unwrap();

        assert_eq!(parsed.tab_width, 2);
        assert_eq!(parsed.horizontal_scroll_margin, 5);
        assert!(parsed.show_line_number);
        assert_eq!(parsed.plugins.enabled, Config::default().plugins.enabled);
        assert_eq!(
            parsed.git.gutter_debounce_high_priority_ms,
            Config::default().git.gutter_debounce_high_priority_ms
        );
        assert_eq!(
            parsed.git.gutter_debounce_normal_ms,
            Config::default().git.gutter_debounce_normal_ms
        );
        assert_eq!(
            parsed.git.git_view_diff_cache_max_entries,
            Config::default().git.git_view_diff_cache_max_entries
        );
        assert_eq!(
            parsed.git.git_view_diff_prefetch_radius,
            Config::default().git.git_view_diff_prefetch_radius
        );
        assert_eq!(parsed.theme.preset, "ansi_dark");
        assert!(parsed.theme.captures.is_empty());
        assert_eq!(parsed.theme.ui.markdown_link_hover_bg, None);
        assert_eq!(parsed.theme.ui.markdown_link_hover_selected_bg, None);
    }

    #[test]
    fn test_git_config_parses_custom_values() {
        let toml_str = r#"
[git]
gutter_debounce_high_priority_ms = 7
gutter_debounce_normal_ms = 150
git_view_diff_cache_max_entries = 99
git_view_diff_prefetch_radius = 3
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 7);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 150);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 99);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 3);
    }

    #[test]
    fn test_theme_config_parses_custom_values() {
        let toml_str = r##"
[theme]
preset = "ansi_light"

[theme.captures]
"comment" = { fg = "#123456", italic = false }
"keyword" = { bold = true }

[theme.ui]
markdown_link_hover_bg = "#111111"
markdown_link_hover_selected_bg = "#222222"
"##;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.theme.preset, "ansi_light");
        assert_eq!(cfg.theme.captures["comment"].fg.as_deref(), Some("#123456"));
        assert_eq!(cfg.theme.captures["comment"].italic, Some(false));
        assert_eq!(cfg.theme.captures["keyword"].bold, Some(true));
        assert_eq!(
            cfg.theme.ui.markdown_link_hover_bg.as_deref(),
            Some("#111111")
        );
        assert_eq!(
            cfg.theme.ui.markdown_link_hover_selected_bg.as_deref(),
            Some("#222222")
        );
    }

    #[test]
    fn test_horizontal_scroll_margin_parses_custom_value() {
        let toml_str = r#"
horizontal_scroll_margin = 9
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.horizontal_scroll_margin, 9);
    }

    #[test]
    fn test_line_number_width_parses_custom_value() {
        let toml_str = r#"
line_number_width = 3
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.line_number_width, 3);
    }

    #[test]
    fn test_line_number_width_alias() {
        let toml_str = r#"
line_number_min_width = 7
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.line_number_width, 7);
    }

    #[test]
    fn test_wrap_parses_and_accepts_aliases() {
        // On by default, so the interesting case is turning it off.
        let cfg: Config = toml::from_str("wrap = false").unwrap();
        assert!(!cfg.wrap);
        let cfg: Config = toml::from_str("line_wrap = false").unwrap();
        assert!(!cfg.wrap);
        let cfg: Config = toml::from_str("soft_wrap = false").unwrap();
        assert!(!cfg.wrap);
        let cfg: Config = toml::from_str("wrap = true").unwrap();
        assert!(cfg.wrap);
    }

    #[test]
    fn test_ui_config_defaults() {
        let cfg = Config::default();
        assert_eq!(cfg.ui.popup_width_percent, 95);
        assert_eq!(cfg.ui.popup_height_percent, 90);
    }

    #[test]
    fn test_ui_config_parses_custom_values() {
        let toml_str = r#"
[ui]
popup_width_percent = 80
popup_height_percent = 75
branch_compare_split_preview = true
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.ui.popup_width_percent, 80);
        assert_eq!(cfg.ui.popup_height_percent, 75);
        assert!(cfg.ui.branch_compare_split_preview);
    }

    #[test]
    fn test_show_dotfiles_defaults_on_and_parses() {
        assert!(Config::default().ui.show_dotfiles);

        let cfg: Config = toml::from_str(
            r#"
[ui]
show_dotfiles = false
"#,
        )
        .unwrap();
        assert!(!cfg.ui.show_dotfiles);
    }

    #[test]
    fn test_respect_gitignore_defaults_off_and_parses() {
        assert!(!Config::default().ui.respect_gitignore);

        let cfg: Config = toml::from_str(
            r#"
[ui]
respect_gitignore = true
"#,
        )
        .unwrap();
        assert!(cfg.ui.respect_gitignore);
        // Independent of show_dotfiles, which keeps its default.
        assert!(cfg.ui.show_dotfiles);
    }

    #[test]
    fn test_theme_os_following_defaults() {
        let cfg = Config::default();
        assert!(!cfg.theme.follow_os_appearance);
        assert_eq!(cfg.theme.preset_dark, "gargo_dark");
        assert_eq!(cfg.theme.preset_light, "gargo_light");

        let cfg: Config = toml::from_str(
            r#"
[theme]
follow_os_appearance = true
preset_light = "gargo_sepia"
"#,
        )
        .unwrap();
        assert!(cfg.theme.follow_os_appearance);
        assert_eq!(cfg.theme.preset_light, "gargo_sepia");
        assert_eq!(cfg.theme.preset_dark, "gargo_dark");
    }

    #[test]
    fn test_ui_config_partial_keeps_defaults() {
        let toml_str = r#"
[ui]
popup_width_percent = 92
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.ui.popup_width_percent, 92);
        assert_eq!(cfg.ui.popup_height_percent, 90);
    }

    #[test]
    fn test_plugin_normalization_maps_old_server_plugins_to_unified_server() {
        // Mix legacy (github_*) and current (gargo_*) ids; all server-ish
        // plugins collapse onto the unified gargo_server.
        let cfg: Config = toml::from_str(
            r#"
[plugins]
enabled = ["lsp", "diff_ui", "github_preview", "github_server", "gargo_preview", "gargo_server"]
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.plugins.normalized_enabled(),
            vec!["lsp".to_string(), "gargo_server".to_string()]
        );
    }

    #[test]
    fn test_legacy_github_plugin_section_still_parses_via_alias() {
        // A config file written before the gargo_* rename uses [plugin.github_server];
        // the serde alias must still bind it (default auto_open_browser is true).
        let cfg: Config = toml::from_str(
            r#"
[plugin.github_server]
auto_open_browser = false
"#,
        )
        .unwrap();
        assert!(!cfg.plugin.gargo_server.auto_open_browser);
    }
}
