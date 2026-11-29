use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::command::lsp::{
    LspClientCommand, LspClientEvent, LspClientHandle, file_uri_to_path, path_to_file_uri,
};
use crate::command::lsp_root::resolve_lsp_root;
use crate::config::{Config, LspLanguageServerRef, LspServerConfig, LspStartMode};
use crate::core::document::DocumentId;
use crate::core::lsp_types::{
    LspCodeActionSelection, LspCommandOrigin, LspCompletionContext, LspCompletionItem,
    LspDiagnostic, LspDocumentLinkSelection, LspLocation, LspRenamePrompt, LspRequestContext,
    LspServerCapabilitySummary, LspServerInstanceId, LspSymbol,
};
use crate::core::markdown_link::{
    ResolvedTarget, bare_url_at_cursor, complete_link_target_at_cursor, resolve_link_target,
};
use crate::core::mode::Mode;
use crate::log::debug_log;
use crate::plugin::types::{
    LspDiagnosticPickerEntry, LspPickerLocation, LspSymbolPickerEntry, Plugin, PluginCommandSpec,
    PluginContext, PluginEvent, PluginOutput,
};

const AUTO_COMPLETION_DEBOUNCE: Duration = Duration::from_millis(45);
const AUTO_SIGNATURE_DEBOUNCE: Duration = Duration::from_millis(20);
const AUTO_INLAY_HINT_DEBOUNCE: Duration = Duration::from_millis(120);
const AUTO_DOCUMENT_HIGHLIGHT_DEBOUNCE: Duration = Duration::from_millis(80);
const AUTO_DOCUMENT_COLOR_DEBOUNCE: Duration = Duration::from_millis(150);
const AUTO_PULL_DIAGNOSTICS_DEBOUNCE: Duration = Duration::from_millis(150);
const FAILED_SERVER_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ServerInstanceKey {
    definition_index: usize,
    root: PathBuf,
}

impl ServerInstanceKey {
    fn public_id(&self) -> LspServerInstanceId {
        LspServerInstanceId {
            definition_index: self.definition_index,
            root: self.root.clone(),
        }
    }

    fn from_public(id: &LspServerInstanceId) -> Self {
        Self {
            definition_index: id.definition_index,
            root: id.root.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeState {
    MissingExecutable,
    Stopped,
    Starting,
    Running,
}

struct LspServerRuntime {
    handle: Option<LspClientHandle>,
    state: RuntimeState,
    capabilities: Option<LspServerCapabilitySummary>,
    retry_after: Option<Instant>,
    expecting_restart_stop: bool,
}

impl LspServerRuntime {
    fn new(executable_available: bool) -> Self {
        if !executable_available {
            return Self {
                handle: None,
                state: RuntimeState::MissingExecutable,
                capabilities: None,
                retry_after: None,
                expecting_restart_stop: false,
            };
        }
        let handle = LspClientHandle::new().ok();
        let state = if handle.is_some() {
            RuntimeState::Stopped
        } else {
            RuntimeState::MissingExecutable
        };
        Self {
            handle,
            state,
            capabilities: None,
            retry_after: None,
            expecting_restart_stop: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentBinding {
    uri: String,
    internal_language_id: String,
    wire_language_id: String,
    instances: Vec<ServerInstanceKey>,
    feature_policies: HashMap<ServerInstanceKey, ServerFeaturePolicy>,
}

#[derive(Debug, Clone)]
struct DetectedLanguage {
    internal_id: String,
    wire_id: String,
    root_markers: Vec<String>,
    server_order: Option<Vec<LspLanguageServerRef>>,
}

#[derive(Debug, Clone)]
struct ScheduledRequest {
    generation: u64,
    due: Instant,
    completion: Option<CompletionRequestOptions>,
}

#[derive(Debug, Clone)]
struct CompletionRequestOptions {
    trigger_kind: u32,
    trigger_character: Option<String>,
    /// Servers whose previous list was incomplete receive trigger kind 3.
    /// Other capable servers are invoked normally so their contribution to a
    /// merged completion list is refreshed rather than silently disappearing.
    incomplete_instances: Option<HashSet<ServerInstanceKey>>,
}

impl CompletionRequestOptions {
    fn trigger_for(&self, key: &ServerInstanceKey) -> (u32, Option<String>) {
        match &self.incomplete_instances {
            Some(instances) if instances.contains(key) => (3, None),
            Some(_) => (1, None),
            None => (self.trigger_kind, self.trigger_character.clone()),
        }
    }
}

#[derive(Debug, Clone)]
struct IncompleteCompletionSession {
    context: LspCompletionContext,
    instances: HashSet<ServerInstanceKey>,
}

#[derive(Debug, Default)]
struct PendingLocations {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    locations: Vec<LspLocation>,
}

#[derive(Debug, Default)]
struct PendingSymbols {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    symbols: Vec<LspSymbol>,
}

#[derive(Debug, Default)]
struct PendingInlayHints {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    hints: Vec<crate::core::lsp_types::LspInlayHint>,
}

#[derive(Debug, Default)]
struct PendingCodeActions {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    actions: Vec<LspCodeActionSelection>,
}

#[derive(Debug, Default)]
struct PendingDocumentHighlights {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    highlights: Vec<crate::core::lsp_types::LspDocumentHighlight>,
}

#[derive(Debug, Default)]
struct PendingDocumentColors {
    pending: HashSet<ServerInstanceKey>,
    context: LspRequestContext,
    colors: Vec<crate::core::lsp_types::LspDocumentColor>,
}

#[derive(Debug, Clone)]
struct PendingFormatBeforeSave {
    server: ServerInstanceKey,
    context: LspRequestContext,
}

#[derive(Debug, Clone, Default)]
struct PublishedDiagnostics {
    version: Option<i64>,
    diagnostics: Vec<LspDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LspFeature {
    Hover,
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    References,
    Completion,
    SignatureHelp,
    DocumentFormatting,
    RangeFormatting,
    DocumentSymbols,
    WorkspaceSymbols,
    InlayHints,
    DocumentHighlights,
    DocumentColors,
    DocumentLinks,
    Rename,
    CodeActions,
    WorkspaceCommand,
    Diagnostics,
    PullDiagnostics,
}

/// Names accepted by Helix's `only-features` / `except-features` schema.
/// Keeping the complete name set here makes unsupported-but-valid Helix names
/// distinguishable from typos while routing only features Gargo implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HelixLspFeature {
    Format,
    GotoDeclaration,
    GotoDefinition,
    GotoTypeDefinition,
    GotoReference,
    GotoImplementation,
    SignatureHelp,
    Hover,
    DocumentHighlight,
    Completion,
    CodeAction,
    DocumentLinks,
    WorkspaceCommand,
    DocumentSymbols,
    WorkspaceSymbols,
    Diagnostics,
    PullDiagnostics,
    RenameSymbol,
    InlayHints,
    DocumentColors,
    CallHierarchy,
}

impl HelixLspFeature {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "format" => Self::Format,
            "goto-declaration" => Self::GotoDeclaration,
            "goto-definition" => Self::GotoDefinition,
            "goto-type-definition" => Self::GotoTypeDefinition,
            "goto-reference" => Self::GotoReference,
            "goto-implementation" => Self::GotoImplementation,
            "signature-help" => Self::SignatureHelp,
            "hover" => Self::Hover,
            "document-highlight" => Self::DocumentHighlight,
            "completion" => Self::Completion,
            "code-action" => Self::CodeAction,
            "document-links" => Self::DocumentLinks,
            "workspace-command" => Self::WorkspaceCommand,
            "document-symbols" => Self::DocumentSymbols,
            "workspace-symbols" => Self::WorkspaceSymbols,
            "diagnostics" => Self::Diagnostics,
            "pull-diagnostics" => Self::PullDiagnostics,
            "rename-symbol" => Self::RenameSymbol,
            "inlay-hints" => Self::InlayHints,
            "document-colors" => Self::DocumentColors,
            "call-hierarchy" => Self::CallHierarchy,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::GotoDeclaration => "goto-declaration",
            Self::GotoDefinition => "goto-definition",
            Self::GotoTypeDefinition => "goto-type-definition",
            Self::GotoReference => "goto-reference",
            Self::GotoImplementation => "goto-implementation",
            Self::SignatureHelp => "signature-help",
            Self::Hover => "hover",
            Self::DocumentHighlight => "document-highlight",
            Self::Completion => "completion",
            Self::CodeAction => "code-action",
            Self::DocumentLinks => "document-links",
            Self::WorkspaceCommand => "workspace-command",
            Self::DocumentSymbols => "document-symbols",
            Self::WorkspaceSymbols => "workspace-symbols",
            Self::Diagnostics => "diagnostics",
            Self::PullDiagnostics => "pull-diagnostics",
            Self::RenameSymbol => "rename-symbol",
            Self::InlayHints => "inlay-hints",
            Self::DocumentColors => "document-colors",
            Self::CallHierarchy => "call-hierarchy",
        }
    }
}

impl LspFeature {
    fn helix_feature(self) -> HelixLspFeature {
        match self {
            Self::Hover => HelixLspFeature::Hover,
            Self::Definition => HelixLspFeature::GotoDefinition,
            Self::Declaration => HelixLspFeature::GotoDeclaration,
            Self::TypeDefinition => HelixLspFeature::GotoTypeDefinition,
            Self::Implementation => HelixLspFeature::GotoImplementation,
            Self::References => HelixLspFeature::GotoReference,
            Self::Completion => HelixLspFeature::Completion,
            Self::SignatureHelp => HelixLspFeature::SignatureHelp,
            Self::DocumentFormatting | Self::RangeFormatting => HelixLspFeature::Format,
            Self::DocumentSymbols => HelixLspFeature::DocumentSymbols,
            Self::WorkspaceSymbols => HelixLspFeature::WorkspaceSymbols,
            Self::InlayHints => HelixLspFeature::InlayHints,
            Self::DocumentHighlights => HelixLspFeature::DocumentHighlight,
            Self::DocumentColors => HelixLspFeature::DocumentColors,
            Self::DocumentLinks => HelixLspFeature::DocumentLinks,
            Self::Rename => HelixLspFeature::RenameSymbol,
            Self::CodeActions => HelixLspFeature::CodeAction,
            Self::WorkspaceCommand => HelixLspFeature::WorkspaceCommand,
            Self::Diagnostics => HelixLspFeature::Diagnostics,
            Self::PullDiagnostics => HelixLspFeature::PullDiagnostics,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ServerFeaturePolicy {
    only: Option<BTreeSet<HelixLspFeature>>,
    except: BTreeSet<HelixLspFeature>,
    unknown: Vec<String>,
}

impl ServerFeaturePolicy {
    fn from_server_ref(server: &LspLanguageServerRef) -> Self {
        fn parse_names(names: &[String], unknown: &mut Vec<String>) -> BTreeSet<HelixLspFeature> {
            names
                .iter()
                .filter_map(|name| match HelixLspFeature::from_name(name) {
                    Some(feature) => Some(feature),
                    None => {
                        if !unknown.contains(name) {
                            unknown.push(name.clone());
                        }
                        None
                    }
                })
                .collect()
        }

        let mut unknown = Vec::new();
        let only = server
            .only_features()
            .and_then(|names| (!names.is_empty()).then(|| parse_names(names, &mut unknown)));
        let except = server
            .except_features()
            .map(|names| parse_names(names, &mut unknown))
            .unwrap_or_default();
        Self {
            only,
            except,
            unknown,
        }
    }

    fn allows(&self, feature: LspFeature) -> bool {
        let feature = feature.helix_feature();
        self.only
            .as_ref()
            .is_none_or(|only| only.contains(&feature))
            && !self.except.contains(&feature)
    }

    fn description(&self) -> String {
        let mut parts = Vec::new();
        if let Some(only) = &self.only {
            parts.push(format!(
                "only:{}",
                only.iter()
                    .map(|feature| feature.name())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        if !self.except.is_empty() {
            parts.push(format!(
                "except:{}",
                self.except
                    .iter()
                    .map(|feature| feature.name())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        if !self.unknown.is_empty() {
            parts.push(format!("unknown:{}", self.unknown.join(",")));
        }
        if parts.is_empty() {
            "all".to_string()
        } else {
            parts.join(";")
        }
    }
}

pub struct LspPlugin {
    commands: Vec<PluginCommandSpec>,
    /// Definitions preserve the user's TOML declaration order. Instance keys
    /// refer to an index here so even accidentally duplicated IDs route
    /// deterministically instead of depending on a HashMap seed.
    server_configs: Vec<LspServerConfig>,
    instances: HashMap<ServerInstanceKey, LspServerRuntime>,
    instance_order: Vec<ServerInstanceKey>,
    doc_bindings: HashMap<DocumentId, DocumentBinding>,
    /// Stable LSP wire version for the current editor generation. Interactive
    /// requests may sync repeatedly without inventing a version the server
    /// never observed.
    doc_versions: HashMap<DocumentId, (i32, u64)>,
    dirty_docs: HashSet<DocumentId>,
    start_mode: LspStartMode,
    pending_completion: HashMap<DocumentId, ScheduledRequest>,
    pending_signature: HashMap<DocumentId, ScheduledRequest>,
    pending_inlay_hint: HashMap<DocumentId, ScheduledRequest>,
    pending_document_highlight: HashMap<DocumentId, ScheduledRequest>,
    pending_document_color: HashMap<DocumentId, ScheduledRequest>,
    pending_pull_diagnostics: HashMap<DocumentId, ScheduledRequest>,
    last_document_highlight_cursor: Option<(DocumentId, u64, u32, u32)>,
    last_inlay_view: HashMap<DocumentId, (u64, usize)>,
    completion_cache: HashMap<(String, u64, u32, u32), Vec<LspCompletionItem>>,
    incomplete_completion_sessions: HashMap<String, IncompleteCompletionSession>,
    /// The most recently user-dismissed completion context for each URI.
    /// Responses for that exact cursor/version are ignored until a fresh
    /// completion request explicitly reopens the session.
    dismissed_completion_contexts: HashMap<String, LspCompletionContext>,
    completion_resolve_pending: HashMap<u64, LspCompletionContext>,
    completion_accept_after_resolve: HashSet<u64>,
    next_completion_candidate_id: u64,
    reference_requests: HashMap<(String, u64), PendingLocations>,
    symbol_requests: HashMap<(String, u64, bool), PendingSymbols>,
    inlay_hint_requests:
        HashMap<(String, u64, crate::core::lsp_types::LspRange), PendingInlayHints>,
    document_highlight_requests: HashMap<(String, u64, u32, u32), PendingDocumentHighlights>,
    document_color_requests: HashMap<(String, u64), PendingDocumentColors>,
    code_action_requests:
        HashMap<(String, u64, crate::core::lsp_types::LspRange), PendingCodeActions>,
    /// Latest wire-version/editor-generation pair sent to each server URI.
    /// Versioned WorkspaceEdits are stamped from this ledger and revalidated
    /// by the application immediately before mutation.
    wire_generations: HashMap<(ServerInstanceKey, String), (i64, u64)>,
    inlay_hints_enabled: bool,
    document_highlights_enabled: bool,
    diagnostics_by_instance: HashMap<(ServerInstanceKey, String), PublishedDiagnostics>,
    /// Pull reports are intentionally independent of publishDiagnostics so
    /// `diagnostics` and `pull-diagnostics` feature filters remain orthogonal.
    pull_diagnostics_by_instance: HashMap<(ServerInstanceKey, String), PublishedDiagnostics>,
    /// Correlates document-formatting responses with an intercepted disk save.
    pending_format_before_save: HashMap<u64, PendingFormatBeforeSave>,
}

fn is_rust_analyzer_command(command: &str) -> bool {
    let Some(name) = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    name.eq_ignore_ascii_case("rust-analyzer") || name.eq_ignore_ascii_case("rust-analyzer.exe")
}

fn command_uses_explicit_path(command: &str) -> bool {
    Path::new(command).components().count() > 1
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn command_exists_in_path(command: &str, path_env: Option<&OsStr>, root: &Path) -> bool {
    if command_uses_explicit_path(command) {
        let path = Path::new(command);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        return is_executable_file(&path);
    }
    let Some(path_env) = path_env else {
        return false;
    };
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(command);
        if is_executable_file(&candidate) {
            return true;
        }
        #[cfg(windows)]
        if is_executable_file(&dir.join(format!("{command}.exe"))) {
            return true;
        }
    }
    false
}

fn server_path_env(config: &LspServerConfig) -> Option<std::ffi::OsString> {
    config
        .environment
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
}

fn server_executable_available(config: &LspServerConfig, root: &Path) -> bool {
    !config.command.trim().is_empty()
        && command_exists_in_path(&config.command, server_path_env(config).as_deref(), root)
}

fn has_rust_project_marker(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file() || dir.join("rust-project.json").is_file()
}

fn server_supports_rust(server: &LspServerConfig) -> bool {
    server
        .languages
        .iter()
        .any(|language| language.eq_ignore_ascii_case("rust"))
}

fn default_rust_analyzer_server() -> LspServerConfig {
    LspServerConfig {
        id: "rust-analyzer".to_string(),
        command: "rust-analyzer".to_string(),
        languages: vec!["rust".to_string()],
        ..LspServerConfig::default()
    }
}

fn effective_server_configs(config: &Config) -> Vec<LspServerConfig> {
    let mut servers = config.lsp.servers.clone();
    if !servers.iter().any(server_supports_rust) {
        servers.push(default_rust_analyzer_server());
    }
    servers
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut p, mut v, mut star, mut checkpoint) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            checkpoint = v;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            checkpoint += 1;
            v = checkpoint;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn root_matches_required_patterns(root: &Path, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|pattern| {
        if !pattern.contains(['*', '?']) {
            return root.join(pattern).exists();
        }
        std::fs::read_dir(root).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| wildcard_matches(pattern, name))
            })
        })
    })
}

fn runtime_supports(runtime: &LspServerRuntime, feature: LspFeature) -> bool {
    if runtime.state == RuntimeState::MissingExecutable {
        return false;
    }
    let Some(capabilities) = &runtime.capabilities else {
        // Requests made during initialize are queued by the protocol worker;
        // that worker performs the final capability gate after initialize.
        return true;
    };
    match feature {
        LspFeature::Hover => capabilities.hover,
        LspFeature::Definition => capabilities.definition,
        LspFeature::Declaration => capabilities.declaration,
        LspFeature::TypeDefinition => capabilities.type_definition,
        LspFeature::Implementation => capabilities.implementation,
        LspFeature::References => capabilities.references,
        LspFeature::Completion => capabilities.completion,
        LspFeature::SignatureHelp => capabilities.signature_help,
        LspFeature::DocumentFormatting => capabilities.document_formatting,
        LspFeature::RangeFormatting => capabilities.range_formatting,
        LspFeature::DocumentSymbols => capabilities.document_symbols,
        LspFeature::WorkspaceSymbols => capabilities.workspace_symbols,
        LspFeature::InlayHints => capabilities.inlay_hints,
        LspFeature::DocumentHighlights => capabilities.document_highlight,
        LspFeature::DocumentColors => capabilities.document_color,
        LspFeature::DocumentLinks => capabilities.document_link,
        LspFeature::Rename => capabilities.rename,
        LspFeature::CodeActions => capabilities.code_actions,
        LspFeature::WorkspaceCommand => capabilities.execute_command,
        // Push diagnostics are notifications and are not represented by a
        // boolean server capability. The document binding is their gate.
        LspFeature::Diagnostics => true,
        LspFeature::PullDiagnostics => capabilities.pull_diagnostics,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionIdentity {
    label: String,
    detail: Option<String>,
    insert_text: Option<String>,
    text_edit: Option<crate::core::lsp_types::LspTextEdit>,
    insert_range: Option<crate::core::lsp_types::LspRange>,
    insert_text_format: Option<u32>,
    additional_text_edits: Vec<crate::core::lsp_types::LspTextEdit>,
    data: Option<serde_json::Value>,
}

fn completion_identity(item: &LspCompletionItem) -> CompletionIdentity {
    CompletionIdentity {
        label: item.label.clone(),
        detail: item.detail.clone(),
        insert_text: item.insert_text.clone(),
        text_edit: item.text_edit.clone(),
        insert_range: item.insert_range,
        insert_text_format: item.insert_text_format,
        additional_text_edits: item.additional_text_edits.clone(),
        data: item.data.clone(),
    }
}

/// Completion duplicates are owned by the earliest server in this document's
/// language-catalog binding. A
/// response from that server may arrive after a lower-priority server, so the
/// cache must allow the preferred source to replace an existing candidate.
fn completion_source_is_preferred_or_same(
    binding: &DocumentBinding,
    incoming: &ServerInstanceKey,
    existing: Option<&LspServerInstanceId>,
) -> bool {
    let Some(existing) = existing else {
        return true;
    };
    let existing = ServerInstanceKey::from_public(existing);
    let incoming_rank = binding
        .instances
        .iter()
        .position(|candidate| candidate == incoming);
    let existing_rank = binding
        .instances
        .iter()
        .position(|candidate| candidate == &existing);
    matches!((incoming_rank, existing_rank), (Some(incoming), Some(existing)) if incoming <= existing)
}

fn diagnostic_identity(
    diagnostic: &LspDiagnostic,
) -> (
    crate::core::lsp_types::LspRange,
    u8,
    String,
    Option<crate::core::lsp_types::LspDiagnosticCode>,
    Option<String>,
) {
    (
        diagnostic.range,
        diagnostic.severity.rank(),
        diagnostic.message.clone(),
        diagnostic.code.clone(),
        diagnostic.source.clone(),
    )
}

fn diagnostic_to_wire_value(diagnostic: &LspDiagnostic) -> serde_json::Value {
    use crate::core::lsp_types::{LspDiagnosticCode, LspDiagnosticTag, LspSeverity};
    let position = |position: crate::core::lsp_types::LspPosition| {
        serde_json::json!({
            "line": position.line,
            "character": position.character_utf16,
        })
    };
    let mut value = serde_json::json!({
        "range": {
            "start": position(diagnostic.range.start),
            "end": position(diagnostic.range.end),
        },
        "severity": match diagnostic.severity {
            LspSeverity::Error => 1,
            LspSeverity::Warning => 2,
            LspSeverity::Info => 3,
            LspSeverity::Hint => 4,
        },
        "message": diagnostic.message,
    });
    if let Some(code) = &diagnostic.code {
        value["code"] = match code {
            LspDiagnosticCode::String(code) => serde_json::Value::String(code.clone()),
            LspDiagnosticCode::Number(code) => serde_json::json!(code),
        };
    }
    if let Some(href) = &diagnostic.code_description_href {
        value["codeDescription"] = serde_json::json!({ "href": href });
    }
    if let Some(source) = &diagnostic.source {
        value["source"] = serde_json::Value::String(source.clone());
    }
    if !diagnostic.tags.is_empty() {
        value["tags"] = serde_json::Value::Array(
            diagnostic
                .tags
                .iter()
                .map(|tag| {
                    serde_json::json!(match tag {
                        LspDiagnosticTag::Unnecessary => 1,
                        LspDiagnosticTag::Deprecated => 2,
                        LspDiagnosticTag::Other(value) => *value,
                    })
                })
                .collect(),
        );
    }
    if !diagnostic.related_information.is_empty() {
        value["relatedInformation"] = serde_json::Value::Array(
            diagnostic
                .related_information
                .iter()
                .map(|related| {
                    serde_json::json!({
                        "location": {
                            "uri": related.uri,
                            "range": {
                                "start": position(related.range.start),
                                "end": position(related.range.end),
                            },
                        },
                        "message": related.message,
                    })
                })
                .collect(),
        );
    }
    if let Some(data) = &diagnostic.data {
        value["data"] = data.clone();
    }
    value
}

fn inlay_hint_range(
    document: &crate::core::document::Document,
) -> crate::core::lsp_types::LspRange {
    let total_lines = document.rope.len_lines().max(1);
    let start_line = document.scroll_offset.min(total_lines - 1);
    // The plugin does not own terminal dimensions. A bounded 200-line window
    // covers the active viewport while keeping requests independent of file
    // size; scrolling schedules a new range.
    let end_line = (start_line + 200).min(total_lines - 1);
    let end_text = document.rope.line(end_line).to_string();
    let end_character_utf16 = end_text
        .trim_end_matches(['\r', '\n'])
        .encode_utf16()
        .count();
    crate::core::lsp_types::LspRange {
        start: crate::core::lsp_types::LspPosition {
            line: start_line,
            character_utf16: 0,
        },
        end: crate::core::lsp_types::LspPosition {
            line: end_line,
            character_utf16: end_character_utf16,
        },
    }
}

impl LspPlugin {
    pub fn new(config: &Config, project_root: &Path) -> Self {
        let server_configs = effective_server_configs(config);
        let mut plugin = Self {
            commands: vec![
                PluginCommandSpec {
                    id: "lsp.hover".to_string(),
                    label: "LSP: Hover".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.goto_definition".to_string(),
                    label: "LSP: Go to Definition".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.goto_declaration".to_string(),
                    label: "LSP: Go to Declaration".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.goto_type_definition".to_string(),
                    label: "LSP: Go to Type Definition".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.goto_implementation".to_string(),
                    label: "LSP: Go to Implementation".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.find_references".to_string(),
                    label: "LSP: Find References".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.completion".to_string(),
                    label: "LSP: Completion".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.signature_help".to_string(),
                    label: "LSP: Signature Help".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.format".to_string(),
                    label: "LSP: Format Document".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.format_selection".to_string(),
                    label: "LSP: Format Selection".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.rename".to_string(),
                    label: "LSP: Rename Symbol".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.code_actions".to_string(),
                    label: "LSP: Code Actions".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.document_symbols".to_string(),
                    label: "LSP: Document Symbols".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.workspace_symbols".to_string(),
                    label: "LSP: Workspace Symbols".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.toggle_inlay_hints".to_string(),
                    label: "LSP: Toggle Inlay Hints".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.document_highlights".to_string(),
                    label: "LSP: Document Highlights".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.document_colors".to_string(),
                    label: "LSP: Document Colors".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.document_links".to_string(),
                    label: "LSP: Document Links".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.toggle_document_highlights".to_string(),
                    label: "LSP: Toggle Document Highlights".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.diagnostic_next".to_string(),
                    label: "LSP: Next Diagnostic".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.diagnostic_previous".to_string(),
                    label: "LSP: Previous Diagnostic".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.diagnostics_document".to_string(),
                    label: "LSP: Document Diagnostics".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.diagnostics_workspace".to_string(),
                    label: "LSP: Workspace Diagnostics".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.restart".to_string(),
                    label: "LSP: Restart".to_string(),
                    category: Some("LSP".to_string()),
                },
                PluginCommandSpec {
                    id: "lsp.health".to_string(),
                    label: "LSP: Health".to_string(),
                    category: Some("LSP".to_string()),
                },
            ],
            server_configs,
            instances: HashMap::new(),
            instance_order: Vec::new(),
            doc_bindings: HashMap::new(),
            doc_versions: HashMap::new(),
            dirty_docs: HashSet::new(),
            start_mode: config.performance.lsp.start_mode,
            pending_completion: HashMap::new(),
            pending_signature: HashMap::new(),
            pending_inlay_hint: HashMap::new(),
            pending_document_highlight: HashMap::new(),
            pending_document_color: HashMap::new(),
            pending_pull_diagnostics: HashMap::new(),
            last_document_highlight_cursor: None,
            last_inlay_view: HashMap::new(),
            completion_cache: HashMap::new(),
            incomplete_completion_sessions: HashMap::new(),
            dismissed_completion_contexts: HashMap::new(),
            completion_resolve_pending: HashMap::new(),
            completion_accept_after_resolve: HashSet::new(),
            next_completion_candidate_id: 1,
            reference_requests: HashMap::new(),
            symbol_requests: HashMap::new(),
            inlay_hint_requests: HashMap::new(),
            document_highlight_requests: HashMap::new(),
            document_color_requests: HashMap::new(),
            code_action_requests: HashMap::new(),
            wire_generations: HashMap::new(),
            inlay_hints_enabled: true,
            document_highlights_enabled: true,
            diagnostics_by_instance: HashMap::new(),
            pull_diagnostics_by_instance: HashMap::new(),
            pending_format_before_save: HashMap::new(),
        };

        debug_log!(
            config,
            "lsp: configured servers in order: {:?}",
            plugin
                .server_configs
                .iter()
                .map(|server| format!("{}:{}", server.id, server.command))
                .collect::<Vec<_>>()
        );

        // Eager mode starts one workspace-root instance per definition. A
        // document with a more specific root will still get its own instance.
        if plugin.start_mode == LspStartMode::Eager {
            let root = resolve_lsp_root(project_root, project_root, &[] as &[&str]);
            for definition_index in 0..plugin.server_configs.len() {
                let key = ServerInstanceKey {
                    definition_index,
                    root: root.clone(),
                };
                plugin.ensure_instance_exists(&key);
                let _ = plugin.ensure_instance_started(&key);
            }
        }
        plugin
    }

    fn detect_language(path: &Path, ctx: &PluginContext) -> Option<DetectedLanguage> {
        let language = ctx
            .editor()
            .language_registry
            .detect_by_extension(&path.to_string_lossy())?;
        let override_config = ctx
            .config()
            .lsp
            .languages
            .iter()
            .rev()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(language.id));
        Some(DetectedLanguage {
            internal_id: language.id.to_string(),
            wire_id: override_config
                .and_then(|config| config.language_id.clone())
                .unwrap_or_else(|| language.lsp_language_id.to_string()),
            root_markers: override_config
                .and_then(|config| config.roots.clone())
                .unwrap_or_else(|| {
                    language
                        .lsp_root_markers
                        .iter()
                        .map(|marker| (*marker).to_string())
                        .collect()
                }),
            server_order: override_config.and_then(|config| config.language_servers.clone()),
        })
    }

    fn desired_binding(&self, doc_id: DocumentId, ctx: &PluginContext) -> Option<DocumentBinding> {
        let document = ctx.document(doc_id)?;
        let path = document.file_path.as_ref()?;
        let uri = path_to_file_uri(path)?;
        let language = Self::detect_language(path, ctx)?;
        let mut instances = Vec::new();
        let mut feature_policies = HashMap::new();

        let definitions: Vec<(usize, ServerFeaturePolicy)> =
            if let Some(server_order) = &language.server_order {
                let mut definitions = Vec::new();
                let mut seen = HashSet::new();
                for server_ref in server_order {
                    let normalized = server_ref.name().to_ascii_lowercase();
                    if !seen.insert(normalized) {
                        continue;
                    }
                    if let Some((index, _)) = self
                        .server_configs
                        .iter()
                        .enumerate()
                        .find(|(_, server)| server.id.eq_ignore_ascii_case(server_ref.name()))
                    {
                        definitions.push((index, ServerFeaturePolicy::from_server_ref(server_ref)));
                    }
                }
                definitions
            } else {
                let mut seen = HashSet::new();
                self.server_configs
                    .iter()
                    .enumerate()
                    .filter_map(|(index, server)| {
                        seen.insert(server.id.to_ascii_lowercase())
                            .then_some((index, ServerFeaturePolicy::default()))
                    })
                    .collect()
            };

        for (definition_index, feature_policy) in definitions {
            let server = &self.server_configs[definition_index];
            if !server
                .languages
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&language.internal_id))
            {
                continue;
            }

            let mut markers = language.root_markers.clone();
            if !server.root.is_empty() && server.root != "project" {
                markers.push(server.root.clone());
            }
            let root = resolve_lsp_root(path, ctx.project_root(), &markers);
            if is_rust_analyzer_command(&server.command) && !has_rust_project_marker(&root) {
                continue;
            }
            if !root_matches_required_patterns(&root, &server.required_root_patterns) {
                continue;
            }
            let key = ServerInstanceKey {
                definition_index,
                root,
            };
            feature_policies.insert(key.clone(), feature_policy);
            instances.push(key);
        }

        Some(DocumentBinding {
            uri,
            internal_language_id: language.internal_id,
            wire_language_id: language.wire_id,
            instances,
            feature_policies,
        })
    }

    fn ensure_instance_exists(&mut self, key: &ServerInstanceKey) {
        if self.instances.contains_key(key) {
            return;
        }
        let Some(config) = self.server_configs.get(key.definition_index) else {
            return;
        };
        let executable_available = server_executable_available(config, &key.root);
        self.instances
            .insert(key.clone(), LspServerRuntime::new(executable_available));
        self.instance_order.push(key.clone());
    }

    fn refresh_missing_executable(&mut self, key: &ServerInstanceKey) {
        let should_refresh = self
            .instances
            .get(key)
            .is_some_and(|runtime| runtime.state == RuntimeState::MissingExecutable);
        if !should_refresh {
            return;
        }
        let Some(config) = self.server_configs.get(key.definition_index) else {
            return;
        };
        if server_executable_available(config, &key.root) {
            self.instances
                .insert(key.clone(), LspServerRuntime::new(true));
        }
    }

    fn ensure_instance_started(&mut self, key: &ServerInstanceKey) -> bool {
        self.ensure_instance_exists(key);
        self.refresh_missing_executable(key);

        let Some(runtime) = self.instances.get(key) else {
            return false;
        };
        match runtime.state {
            RuntimeState::Running | RuntimeState::Starting => return true,
            RuntimeState::MissingExecutable => return false,
            RuntimeState::Stopped => {}
        }
        if runtime
            .retry_after
            .is_some_and(|retry| retry > Instant::now())
        {
            return false;
        }

        let Some(config) = self.server_configs.get(key.definition_index).cloned() else {
            return false;
        };
        let Some(runtime) = self.instances.get_mut(key) else {
            return false;
        };
        let Some(handle) = runtime.handle.as_ref() else {
            runtime.state = RuntimeState::MissingExecutable;
            return false;
        };
        if handle
            .command_tx
            .send(LspClientCommand::Start {
                project_root: key.root.clone(),
                command: config.command,
                args: config.args,
                environment: config.environment,
                initialization_options: config.initialization_options,
                timeout_secs: config.timeout_secs,
            })
            .is_err()
        {
            runtime.state = RuntimeState::Stopped;
            runtime.retry_after = Some(Instant::now() + FAILED_SERVER_RETRY_DELAY);
            return false;
        }
        runtime.state = RuntimeState::Starting;
        runtime.capabilities = None;
        true
    }

    fn rebind_document(&mut self, doc_id: DocumentId, ctx: &PluginContext) {
        let desired = self.desired_binding(doc_id, ctx);
        if self.doc_bindings.get(&doc_id) == desired.as_ref() {
            return;
        }

        if let Some(old) = self.doc_bindings.remove(&doc_id) {
            self.dismissed_completion_contexts.remove(&old.uri);
            for key in old.instances {
                if let Some(handle) = self
                    .instances
                    .get(&key)
                    .and_then(|runtime| runtime.handle.as_ref())
                {
                    let _ = handle.command_tx.send(LspClientCommand::DidClose {
                        uri: old.uri.clone(),
                    });
                }
                self.wire_generations.remove(&(key, old.uri.clone()));
            }
        }

        let Some(binding) = desired else {
            self.dirty_docs.remove(&doc_id);
            self.doc_versions.remove(&doc_id);
            return;
        };
        for key in &binding.instances {
            self.ensure_instance_exists(key);
        }
        self.doc_bindings.insert(doc_id, binding);
        self.dirty_docs.insert(doc_id);
    }

    fn close_document(&mut self, doc_id: DocumentId) {
        if let Some(binding) = self.doc_bindings.remove(&doc_id) {
            for key in binding.instances {
                if let Some(handle) = self
                    .instances
                    .get(&key)
                    .and_then(|runtime| runtime.handle.as_ref())
                {
                    let _ = handle.command_tx.send(LspClientCommand::DidClose {
                        uri: binding.uri.clone(),
                    });
                }
                self.wire_generations.remove(&(key, binding.uri.clone()));
            }
            self.diagnostics_by_instance
                .retain(|(_, uri), _| uri != &binding.uri);
            self.pull_diagnostics_by_instance
                .retain(|(_, uri), _| uri != &binding.uri);
            self.completion_cache
                .retain(|(uri, _, _, _), _| uri != &binding.uri);
            self.incomplete_completion_sessions.remove(&binding.uri);
            self.dismissed_completion_contexts.remove(&binding.uri);
            let stale_candidates: HashSet<_> = self
                .completion_resolve_pending
                .iter()
                .filter(|(_, context)| context.uri == binding.uri)
                .map(|(candidate_id, _)| *candidate_id)
                .collect();
            self.completion_resolve_pending
                .retain(|candidate_id, _| !stale_candidates.contains(candidate_id));
            self.completion_accept_after_resolve
                .retain(|candidate_id| !stale_candidates.contains(candidate_id));
            self.reference_requests
                .retain(|(uri, _), _| uri != &binding.uri);
            self.symbol_requests
                .retain(|(uri, _, _), _| uri != &binding.uri);
            self.inlay_hint_requests
                .retain(|(uri, _, _), _| uri != &binding.uri);
            self.document_highlight_requests
                .retain(|(uri, _, _, _), _| uri != &binding.uri);
            self.document_color_requests
                .retain(|(uri, _), _| uri != &binding.uri);
            self.code_action_requests
                .retain(|(uri, _, _), _| uri != &binding.uri);
        }
        self.dirty_docs.remove(&doc_id);
        self.doc_versions.remove(&doc_id);
        self.pending_completion.remove(&doc_id);
        self.pending_signature.remove(&doc_id);
        self.pending_inlay_hint.remove(&doc_id);
        self.pending_document_highlight.remove(&doc_id);
        self.pending_document_color.remove(&doc_id);
        self.pending_pull_diagnostics.remove(&doc_id);
        if self
            .last_document_highlight_cursor
            .is_some_and(|(cached_doc_id, _, _, _)| cached_doc_id == doc_id)
        {
            self.last_document_highlight_cursor = None;
        }
        self.last_inlay_view.remove(&doc_id);
    }

    /// Queue didOpen/didChange for every attached server before an interactive
    /// request. Returns false only when a stopped server is in retry backoff;
    /// missing executables are a stable health state and do not keep a document
    /// perpetually dirty.
    fn sync_document(&mut self, doc_id: DocumentId, ctx: &PluginContext) -> bool {
        let Some(document) = ctx.document(doc_id) else {
            return true;
        };
        let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
            return true;
        };
        if binding.instances.is_empty() {
            return true;
        }

        let version_state = self.doc_versions.entry(doc_id).or_insert((0, u64::MAX));
        if version_state.1 != document.version {
            version_state.0 = version_state.0.saturating_add(1);
            version_state.1 = document.version;
        }
        let version = version_state.0;
        let editor_generation = document.version;
        let text = document.rope.to_string();
        let mut retry_needed = false;

        for key in &binding.instances {
            if !self.ensure_instance_started(key) {
                if self
                    .instances
                    .get(key)
                    .is_some_and(|runtime| runtime.state == RuntimeState::Stopped)
                {
                    retry_needed = true;
                }
                continue;
            }
            if let Some(handle) = self
                .instances
                .get(key)
                .and_then(|runtime| runtime.handle.as_ref())
                && handle
                    .command_tx
                    .send(LspClientCommand::SyncFull {
                        uri: binding.uri.clone(),
                        language_id: binding.wire_language_id.clone(),
                        version,
                        text: text.clone(),
                    })
                    .is_ok()
            {
                self.wire_generations.insert(
                    (key.clone(), binding.uri.clone()),
                    (i64::from(version), editor_generation),
                );
            }
        }
        !retry_needed
    }

    fn feature_instances(&self, doc_id: DocumentId, feature: LspFeature) -> Vec<ServerInstanceKey> {
        self.doc_bindings
            .get(&doc_id)
            .map(|binding| {
                binding
                    .instances
                    .iter()
                    .filter(|key| {
                        binding
                            .feature_policies
                            .get(*key)
                            .is_none_or(|policy| policy.allows(feature))
                            && self
                                .instances
                                .get(*key)
                                .is_some_and(|runtime| runtime_supports(runtime, feature))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn request_feature(
        &mut self,
        doc_id: DocumentId,
        feature: LspFeature,
        ctx: &PluginContext,
        completion_request: Option<CompletionRequestOptions>,
    ) -> usize {
        self.rebind_document(doc_id, ctx);
        let _ = self.sync_document(doc_id, ctx);
        self.dirty_docs.remove(&doc_id);

        let Some(document) = ctx.document(doc_id) else {
            return 0;
        };
        let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
            return 0;
        };
        let (line, character_utf16) = document.cursor_position_utf16();
        let generation = document.version;
        let requested_inlay_range =
            (feature == LspFeature::InlayHints).then(|| inlay_hint_range(document));
        let mut keys = self.feature_instances(doc_id, feature);
        if matches!(
            feature,
            LspFeature::Hover
                | LspFeature::Definition
                | LspFeature::Declaration
                | LspFeature::TypeDefinition
                | LspFeature::Implementation
                | LspFeature::SignatureHelp
                | LspFeature::DocumentFormatting
                | LspFeature::RangeFormatting
                | LspFeature::DocumentLinks
        ) {
            keys.truncate(1);
        }

        let mut sent = HashSet::new();
        for key in keys {
            if !self.ensure_instance_started(&key) {
                continue;
            }
            let Some(handle) = self
                .instances
                .get(&key)
                .and_then(|runtime| runtime.handle.as_ref())
            else {
                continue;
            };
            let result = match feature {
                LspFeature::Hover => handle.command_tx.send(LspClientCommand::RequestHover {
                    uri: binding.uri.clone(),
                    line,
                    character_utf16,
                    generation,
                }),
                LspFeature::Definition => {
                    handle.command_tx.send(LspClientCommand::RequestDefinition {
                        uri: binding.uri.clone(),
                        line,
                        character_utf16,
                        generation,
                    })
                }
                LspFeature::Declaration => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDeclaration {
                            uri: binding.uri.clone(),
                            line,
                            character_utf16,
                            generation,
                        })
                }
                LspFeature::TypeDefinition => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestTypeDefinition {
                            uri: binding.uri.clone(),
                            line,
                            character_utf16,
                            generation,
                        })
                }
                LspFeature::Implementation => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestImplementation {
                            uri: binding.uri.clone(),
                            line,
                            character_utf16,
                            generation,
                        })
                }
                LspFeature::References => {
                    handle.command_tx.send(LspClientCommand::RequestReferences {
                        uri: binding.uri.clone(),
                        line,
                        character_utf16,
                        generation,
                    })
                }
                LspFeature::Completion => {
                    let request = completion_request
                        .as_ref()
                        .expect("completion request options are provided");
                    let (trigger_kind, trigger_character) = request.trigger_for(&key);
                    handle.command_tx.send(LspClientCommand::RequestCompletion {
                        uri: binding.uri.clone(),
                        line,
                        character_utf16,
                        generation,
                        trigger_kind: Some(trigger_kind),
                        trigger_character,
                    })
                }
                LspFeature::SignatureHelp => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestSignatureHelp {
                            uri: binding.uri.clone(),
                            line,
                            character_utf16,
                            generation,
                        })
                }
                LspFeature::DocumentFormatting => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentFormatting {
                            uri: binding.uri.clone(),
                            generation,
                            request_token: None,
                            tab_size: ctx.config().tab_width as u32,
                            insert_spaces: true,
                        })
                }
                LspFeature::RangeFormatting => {
                    let range = document.selection_range().and_then(|(start, end)| {
                        let position = |char_index: usize| {
                            let line = document.rope.char_to_line(char_index);
                            let line_start = document.rope.line_to_char(line);
                            crate::core::lsp_types::LspPosition {
                                line,
                                character_utf16: document
                                    .char_col_to_utf16(line, char_index - line_start),
                            }
                        };
                        (start < end).then(|| crate::core::lsp_types::LspRange {
                            start: position(start),
                            end: position(end),
                        })
                    });
                    let Some(range) = range else {
                        continue;
                    };
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestRangeFormatting {
                            uri: binding.uri.clone(),
                            range,
                            generation,
                            tab_size: ctx.config().tab_width as u32,
                            insert_spaces: true,
                        })
                }
                LspFeature::DocumentSymbols => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentSymbols {
                            uri: binding.uri.clone(),
                            generation,
                        })
                }
                LspFeature::WorkspaceSymbols => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestWorkspaceSymbols {
                            query: String::new(),
                            context_uri: binding.uri.clone(),
                            generation,
                        })
                }
                LspFeature::InlayHints => {
                    handle.command_tx.send(LspClientCommand::RequestInlayHints {
                        uri: binding.uri.clone(),
                        range: requested_inlay_range.expect("inlay range is prepared"),
                        generation,
                    })
                }
                LspFeature::DocumentHighlights => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentHighlights {
                            uri: binding.uri.clone(),
                            line,
                            character_utf16,
                            generation,
                        })
                }
                LspFeature::DocumentColors => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentColors {
                            uri: binding.uri.clone(),
                            generation,
                        })
                }
                LspFeature::DocumentLinks => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentLinks {
                            uri: binding.uri.clone(),
                            generation,
                        })
                }
                LspFeature::PullDiagnostics => {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestDocumentDiagnostics {
                            uri: binding.uri.clone(),
                            generation,
                        })
                }
                LspFeature::Rename
                | LspFeature::CodeActions
                | LspFeature::WorkspaceCommand
                | LspFeature::Diagnostics => continue,
            };
            if result.is_ok() {
                sent.insert(key);
            }
        }

        if feature == LspFeature::Completion && !sent.is_empty() {
            // A fresh manual/automatic request that was actually sent
            // intentionally reopens this cursor session after a prior Esc or
            // modal-palette dismiss. Keep the tombstone if no server accepted
            // the new request so an older in-flight response stays suppressed.
            self.dismissed_completion_contexts.remove(&binding.uri);
        }

        if feature == LspFeature::References && !sent.is_empty() {
            self.reference_requests.insert(
                (binding.uri.clone(), generation),
                PendingLocations {
                    pending: sent.clone(),
                    context: LspRequestContext::document_position(
                        binding.uri.clone(),
                        generation,
                        line,
                        character_utf16,
                    ),
                    locations: Vec::new(),
                },
            );
        }
        if matches!(
            feature,
            LspFeature::DocumentSymbols | LspFeature::WorkspaceSymbols
        ) && !sent.is_empty()
        {
            self.symbol_requests.insert(
                (
                    binding.uri.clone(),
                    generation,
                    feature == LspFeature::WorkspaceSymbols,
                ),
                PendingSymbols {
                    pending: sent.clone(),
                    context: LspRequestContext::document(binding.uri.clone(), generation),
                    ..PendingSymbols::default()
                },
            );
        }
        if feature == LspFeature::InlayHints && !sent.is_empty() {
            let range = requested_inlay_range.expect("inlay range is prepared");
            self.inlay_hint_requests
                .retain(|(uri, cached_generation, cached_range), _| {
                    uri != &binding.uri
                        || (*cached_generation == generation && *cached_range == range)
                });
            self.inlay_hint_requests.insert(
                (binding.uri.clone(), generation, range),
                PendingInlayHints {
                    pending: sent.clone(),
                    context: LspRequestContext::document_range(
                        binding.uri.clone(),
                        generation,
                        range,
                    ),
                    ..PendingInlayHints::default()
                },
            );
        }
        if feature == LspFeature::DocumentHighlights && !sent.is_empty() {
            self.document_highlight_requests.retain(
                |(uri, cached_generation, cached_line, cached_character), _| {
                    uri != &binding.uri
                        || (*cached_generation == generation
                            && *cached_line == line
                            && *cached_character == character_utf16)
                },
            );
            self.document_highlight_requests.insert(
                (binding.uri.clone(), generation, line, character_utf16),
                PendingDocumentHighlights {
                    pending: sent.clone(),
                    context: LspRequestContext::document_position(
                        binding.uri.clone(),
                        generation,
                        line,
                        character_utf16,
                    ),
                    ..PendingDocumentHighlights::default()
                },
            );
        }
        if feature == LspFeature::DocumentColors && !sent.is_empty() {
            self.document_color_requests
                .retain(|(uri, cached_generation), _| {
                    uri != &binding.uri || *cached_generation == generation
                });
            self.document_color_requests.insert(
                (binding.uri.clone(), generation),
                PendingDocumentColors {
                    pending: sent.clone(),
                    context: LspRequestContext::document(binding.uri.clone(), generation),
                    ..PendingDocumentColors::default()
                },
            );
        }
        sent.len()
    }

    fn request_format_before_save(
        &mut self,
        doc_id: DocumentId,
        context: &LspRequestContext,
        ctx: &PluginContext,
    ) -> Option<ServerInstanceKey> {
        let token = context.request_token?;
        self.rebind_document(doc_id, ctx);
        let _ = self.sync_document(doc_id, ctx);
        self.dirty_docs.remove(&doc_id);
        let document = ctx.document(doc_id)?;
        let binding = self.doc_bindings.get(&doc_id)?.clone();
        if document.version != context.generation
            || context.uri.as_deref() != Some(binding.uri.as_str())
        {
            return None;
        }
        let key = self
            .feature_instances(doc_id, LspFeature::DocumentFormatting)
            .into_iter()
            .next()?;
        if !self.ensure_instance_started(&key) {
            return None;
        }
        let handle = self.instances.get(&key)?.handle.as_ref()?;
        handle
            .command_tx
            .send(LspClientCommand::RequestDocumentFormatting {
                uri: binding.uri,
                generation: context.generation,
                request_token: Some(token),
                tab_size: ctx.config().tab_width as u32,
                insert_spaces: true,
            })
            .ok()?;
        Some(key)
    }

    /// A request can be queued while the first ordered server is still
    /// initializing. If initialization later proves that this server does not
    /// support a single-result feature, continue with the next ordered server
    /// instead of surfacing a false "unsupported" result. RPC errors returned
    /// by a capable server deliberately do not take this path.
    fn retry_locally_unsupported_single_result(
        &mut self,
        failed_key: &ServerInstanceKey,
        method: &str,
        context: &LspRequestContext,
        ctx: &PluginContext,
    ) -> Option<ServerInstanceKey> {
        let feature = match method {
            "textDocument/hover" => LspFeature::Hover,
            "textDocument/definition" => LspFeature::Definition,
            "textDocument/declaration" => LspFeature::Declaration,
            "textDocument/typeDefinition" => LspFeature::TypeDefinition,
            "textDocument/implementation" => LspFeature::Implementation,
            "textDocument/signatureHelp" => LspFeature::SignatureHelp,
            "textDocument/formatting" => LspFeature::DocumentFormatting,
            "textDocument/rangeFormatting" => LspFeature::RangeFormatting,
            "textDocument/documentLink" => LspFeature::DocumentLinks,
            _ => return None,
        };
        if !Self::response_is_current(ctx, context) {
            return None;
        }
        let uri = context.uri.as_ref()?;
        let binding = self
            .doc_bindings
            .values()
            .find(|binding| &binding.uri == uri)
            .cloned()?;
        let failed_index = binding
            .instances
            .iter()
            .position(|candidate| candidate == failed_key)?;

        for key in binding.instances.iter().skip(failed_index + 1) {
            let allowed = binding
                .feature_policies
                .get(key)
                .is_none_or(|policy| policy.allows(feature));
            if !allowed
                || !self
                    .instances
                    .get(key)
                    .is_some_and(|runtime| runtime_supports(runtime, feature))
                || !self.ensure_instance_started(key)
            {
                continue;
            }
            let Some(handle) = self
                .instances
                .get(key)
                .and_then(|runtime| runtime.handle.as_ref())
            else {
                continue;
            };
            let command = match feature {
                LspFeature::Hover
                | LspFeature::Definition
                | LspFeature::Declaration
                | LspFeature::TypeDefinition
                | LspFeature::Implementation
                | LspFeature::SignatureHelp => {
                    let (Some(line), Some(character_utf16)) =
                        (context.line, context.character_utf16)
                    else {
                        return None;
                    };
                    match feature {
                        LspFeature::Hover => LspClientCommand::RequestHover {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        LspFeature::Definition => LspClientCommand::RequestDefinition {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        LspFeature::Declaration => LspClientCommand::RequestDeclaration {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        LspFeature::TypeDefinition => LspClientCommand::RequestTypeDefinition {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        LspFeature::Implementation => LspClientCommand::RequestImplementation {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        LspFeature::SignatureHelp => LspClientCommand::RequestSignatureHelp {
                            uri: uri.clone(),
                            line,
                            character_utf16,
                            generation: context.generation,
                        },
                        _ => unreachable!(),
                    }
                }
                LspFeature::DocumentFormatting => LspClientCommand::RequestDocumentFormatting {
                    uri: uri.clone(),
                    generation: context.generation,
                    request_token: context.request_token,
                    tab_size: ctx.config().tab_width as u32,
                    insert_spaces: true,
                },
                LspFeature::RangeFormatting => {
                    let range = context.range?;
                    LspClientCommand::RequestRangeFormatting {
                        uri: uri.clone(),
                        range,
                        generation: context.generation,
                        tab_size: ctx.config().tab_width as u32,
                        insert_spaces: true,
                    }
                }
                LspFeature::DocumentLinks => LspClientCommand::RequestDocumentLinks {
                    uri: uri.clone(),
                    generation: context.generation,
                },
                _ => unreachable!(),
            };
            if handle.command_tx.send(command).is_ok() {
                return Some(key.clone());
            }
        }
        None
    }

    fn request_rename(&mut self, doc_id: DocumentId, ctx: &PluginContext) -> Vec<PluginOutput> {
        self.rebind_document(doc_id, ctx);
        let _ = self.sync_document(doc_id, ctx);
        self.dirty_docs.remove(&doc_id);
        let Some(document) = ctx.document(doc_id) else {
            return vec![PluginOutput::Message(
                "Rename requires an active document".to_string(),
            )];
        };
        let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
            return vec![PluginOutput::Message(
                "No capable LSP server; run LSP: Health".to_string(),
            )];
        };
        let Some(key) = self
            .feature_instances(doc_id, LspFeature::Rename)
            .into_iter()
            .next()
        else {
            return vec![PluginOutput::Message(
                "No LSP server advertises rename support".to_string(),
            )];
        };
        if !self.ensure_instance_started(&key) {
            return vec![PluginOutput::Message(
                "No capable LSP server; run LSP: Health".to_string(),
            )];
        }
        let (line, character_utf16) = document.cursor_position_utf16();
        let context = LspRequestContext::document_position(
            binding.uri.clone(),
            document.version,
            line,
            character_utf16,
        );
        let placeholder = Self::default_rename_placeholder(document);
        let prepare_supported = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.capabilities.as_ref())
            .map(|capabilities| capabilities.prepare_rename);
        if prepare_supported == Some(false) {
            return vec![PluginOutput::PromptLspRename(LspRenamePrompt {
                server: key.public_id(),
                context,
                range: None,
                placeholder,
            })];
        }
        let sent = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.handle.as_ref())
            .is_some_and(|handle| {
                handle
                    .command_tx
                    .send(LspClientCommand::RequestPrepareRename {
                        uri: binding.uri,
                        line,
                        character_utf16,
                        generation: document.version,
                    })
                    .is_ok()
            });
        if sent {
            Vec::new()
        } else {
            vec![PluginOutput::Message(
                "Failed to request LSP rename".to_string(),
            )]
        }
    }

    fn request_code_actions(
        &mut self,
        doc_id: DocumentId,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        self.rebind_document(doc_id, ctx);
        let _ = self.sync_document(doc_id, ctx);
        self.dirty_docs.remove(&doc_id);
        let Some(document) = ctx.document(doc_id) else {
            return Vec::new();
        };
        let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
            return vec![PluginOutput::Message(
                "No capable LSP server; run LSP: Health".to_string(),
            )];
        };
        let range = Self::code_action_range(document);
        let mut sent = HashSet::new();
        for key in self.feature_instances(doc_id, LspFeature::CodeActions) {
            if !self.ensure_instance_started(&key) {
                continue;
            }
            let diagnostics = self
                .diagnostics_for_instance_uri(&key, &binding.uri)
                .iter()
                .filter(|diagnostic| {
                    let key = |position: crate::core::lsp_types::LspPosition| {
                        (position.line, position.character_utf16)
                    };
                    key(diagnostic.range.start) < key(range.end)
                        && key(range.start) < key(diagnostic.range.end)
                        || (range.start == range.end
                            && key(diagnostic.range.start) <= key(range.start)
                            && key(range.start) <= key(diagnostic.range.end))
                })
                .map(diagnostic_to_wire_value)
                .collect();
            if self
                .instances
                .get(&key)
                .and_then(|runtime| runtime.handle.as_ref())
                .is_some_and(|handle| {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestCodeActions {
                            uri: binding.uri.clone(),
                            range,
                            generation: document.version,
                            diagnostics,
                        })
                        .is_ok()
                })
            {
                sent.insert(key);
            }
        }
        if sent.is_empty() {
            return vec![PluginOutput::Message(
                "No LSP server advertises code action support".to_string(),
            )];
        }
        self.code_action_requests.insert(
            (binding.uri.clone(), document.version, range),
            PendingCodeActions {
                pending: sent,
                context: LspRequestContext::document_range(
                    binding.uri.clone(),
                    document.version,
                    range,
                ),
                actions: Vec::new(),
            },
        );
        Vec::new()
    }

    fn select_code_action(
        &mut self,
        selection: &LspCodeActionSelection,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        if !Self::response_is_current(ctx, &selection.context) {
            return vec![PluginOutput::Message(
                "Discarded stale LSP code action".to_string(),
            )];
        }
        if let Some(reason) = selection.action.disabled_reason.as_deref() {
            return vec![PluginOutput::Message(format!(
                "Code action is disabled: {reason}"
            ))];
        }
        let key = ServerInstanceKey::from_public(&selection.server);
        let can_resolve = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.capabilities.as_ref())
            .is_some_and(|capabilities| capabilities.code_action_resolve);
        if can_resolve
            && selection.action.data.is_some()
            && selection.action.edit.is_none()
            && selection.action.command.is_none()
        {
            let sent = self
                .instances
                .get(&key)
                .and_then(|runtime| runtime.handle.as_ref())
                .is_some_and(|handle| {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestCodeActionResolve {
                            action: Box::new(selection.action.clone()),
                            context: selection.context.clone(),
                        })
                        .is_ok()
                });
            return if sent {
                Vec::new()
            } else {
                vec![PluginOutput::Message(
                    "Failed to resolve LSP code action".to_string(),
                )]
            };
        }
        vec![PluginOutput::ApplyLspCodeAction(selection.clone())]
    }

    fn safe_document_link_target(target: &str) -> Result<String, String> {
        let parsed = url::Url::parse(target)
            .map_err(|_| "Document link target is not an absolute URL".to_string())?;
        match parsed.scheme() {
            "http" | "https" | "mailto" => Ok(parsed.into()),
            scheme => Err(format!("Refused LSP document link scheme: {scheme}")),
        }
    }

    fn select_document_link(
        &mut self,
        selection: &LspDocumentLinkSelection,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        if !Self::document_response_is_current(ctx, &selection.context) {
            return vec![PluginOutput::Message(
                "Discarded stale LSP document link".to_string(),
            )];
        }
        let key = ServerInstanceKey::from_public(&selection.server);
        let enabled = selection.context.uri.as_deref().is_some_and(|uri| {
            self.doc_bindings.values().any(|binding| {
                binding.uri == uri
                    && binding.instances.contains(&key)
                    && binding
                        .feature_policies
                        .get(&key)
                        .is_none_or(|policy| policy.allows(LspFeature::DocumentLinks))
            })
        });
        if !enabled {
            return vec![PluginOutput::Message(
                "LSP document links are disabled by language-server feature filters".to_string(),
            )];
        }
        if let Some(target) = selection.link.target.as_deref() {
            return match Self::safe_document_link_target(target) {
                Ok(target) => vec![PluginOutput::OpenUrl(target)],
                Err(message) => vec![PluginOutput::Message(message)],
            };
        }
        let can_resolve = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.capabilities.as_ref())
            .is_some_and(|capabilities| capabilities.document_link_resolve);
        if !can_resolve {
            return vec![PluginOutput::Message(
                "Selected LSP document link has no target".to_string(),
            )];
        }
        let sent = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.handle.as_ref())
            .is_some_and(|handle| {
                handle
                    .command_tx
                    .send(LspClientCommand::RequestDocumentLinkResolve {
                        link: Box::new(selection.link.clone()),
                        context: selection.context.clone(),
                    })
                    .is_ok()
            });
        if sent {
            Vec::new()
        } else {
            vec![PluginOutput::Message(
                "Failed to resolve LSP document link".to_string(),
            )]
        }
    }

    fn execute_lsp_command(
        &mut self,
        server: &LspServerInstanceId,
        context: &LspRequestContext,
        command: &crate::core::lsp_types::LspCommand,
        origin: LspCommandOrigin,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        if !Self::response_is_current(ctx, context) {
            return vec![PluginOutput::Message(
                "Discarded stale LSP command".to_string(),
            )];
        }
        let key = ServerInstanceKey::from_public(server);
        let policy_feature = match origin {
            LspCommandOrigin::CodeAction => LspFeature::CodeActions,
            LspCommandOrigin::Workspace => LspFeature::WorkspaceCommand,
        };
        let command_enabled = context.uri.as_deref().is_some_and(|uri| {
            self.doc_bindings.values().any(|binding| {
                binding.uri == uri
                    && binding.instances.contains(&key)
                    && binding
                        .feature_policies
                        .get(&key)
                        .is_none_or(|policy| policy.allows(policy_feature))
            })
        });
        if !command_enabled {
            return vec![PluginOutput::Message(format!(
                "LSP {} command is disabled by language-server feature filters",
                match origin {
                    LspCommandOrigin::CodeAction => "code-action",
                    LspCommandOrigin::Workspace => "workspace",
                }
            ))];
        }
        let sent = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.handle.as_ref())
            .is_some_and(|handle| {
                handle
                    .command_tx
                    .send(LspClientCommand::RequestExecuteCommand {
                        command: command.clone(),
                        context: context.clone(),
                    })
                    .is_ok()
            });
        if sent {
            Vec::new()
        } else {
            vec![PluginOutput::Message(
                "Failed to execute advertised LSP command".to_string(),
            )]
        }
    }

    fn schedule_automatic_requests(
        &mut self,
        doc_id: DocumentId,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let mut output = vec![PluginOutput::CloseLspCompletion];
        let Some(document) = ctx.document(doc_id) else {
            return output;
        };
        if ctx.editor().active_buffer().id == doc_id {
            self.pending_document_color.insert(
                doc_id,
                ScheduledRequest {
                    generation: document.version,
                    due: Instant::now() + AUTO_DOCUMENT_COLOR_DEBOUNCE,
                    completion: None,
                },
            );
            if let Some(uri) = self
                .doc_bindings
                .get(&doc_id)
                .map(|binding| binding.uri.clone())
            {
                output.push(PluginOutput::ClearLspDocumentColors { uri });
            }
        }
        if self.document_highlights_enabled && ctx.editor().active_buffer().id == doc_id {
            let (line, character_utf16) = document.cursor_position_utf16();
            self.last_document_highlight_cursor =
                Some((doc_id, document.version, line, character_utf16));
            self.pending_document_highlight.insert(
                doc_id,
                ScheduledRequest {
                    generation: document.version,
                    due: Instant::now() + AUTO_DOCUMENT_HIGHLIGHT_DEBOUNCE,
                    completion: None,
                },
            );
            if let Some(uri) = self
                .doc_bindings
                .get(&doc_id)
                .map(|binding| binding.uri.clone())
            {
                output.push(PluginOutput::ClearLspDocumentHighlights { uri });
            }
        }
        if self.inlay_hints_enabled && ctx.editor().active_buffer().id == doc_id {
            self.last_inlay_view
                .insert(doc_id, (document.version, document.scroll_offset));
            self.pending_inlay_hint.insert(
                doc_id,
                ScheduledRequest {
                    generation: document.version,
                    due: Instant::now() + AUTO_INLAY_HINT_DEBOUNCE,
                    completion: None,
                },
            );
            if let Some(uri) = self
                .doc_bindings
                .get(&doc_id)
                .map(|binding| binding.uri.clone())
            {
                output.push(PluginOutput::ClearLspInlayHints { uri });
            }
        }
        if ctx.editor().mode != Mode::Insert || ctx.editor().active_buffer().id != doc_id {
            self.pending_completion.remove(&doc_id);
            self.pending_signature.remove(&doc_id);
            if let Some(uri) = self
                .doc_bindings
                .get(&doc_id)
                .map(|binding| binding.uri.clone())
            {
                self.incomplete_completion_sessions.remove(&uri);
            }
            return output;
        }
        let cursor = document.cursor();
        let previous = cursor.checked_sub(1).map(|index| document.rope.char(index));
        let generation = document.version;
        let now = Instant::now();

        let configured_completion_triggers: HashSet<String> = self
            .feature_instances(doc_id, LspFeature::Completion)
            .iter()
            .filter_map(|key| self.instances.get(key))
            .filter_map(|runtime| runtime.capabilities.as_ref())
            .flat_map(|capabilities| capabilities.completion_trigger_characters.iter().cloned())
            .collect();
        let completion_trigger = previous
            .map(|character| character.to_string())
            .filter(|character| configured_completion_triggers.contains(character));
        let completes_word = previous.is_some_and(|character| {
            character.is_alphanumeric() || character == '_' || character == '$'
        });
        let (line, character_utf16) = document.cursor_position_utf16();
        let completion_context =
            self.doc_bindings
                .get(&doc_id)
                .map(|binding| LspCompletionContext {
                    uri: binding.uri.clone(),
                    generation,
                    line,
                    character_utf16,
                });
        let capable: HashSet<_> = self
            .feature_instances(doc_id, LspFeature::Completion)
            .into_iter()
            .collect();
        let incomplete_instances = completion_context
            .as_ref()
            .and_then(|completion_context| {
                self.incomplete_completion_sessions
                    .get_mut(&completion_context.uri)
                    .map(|session| {
                        session.instances.retain(|key| capable.contains(key));
                        session.context = completion_context.clone();
                        session.instances.clone()
                    })
            })
            .filter(|instances| !instances.is_empty());
        if let Some(instances) = incomplete_instances {
            self.pending_completion.insert(
                doc_id,
                ScheduledRequest {
                    generation,
                    due: now + AUTO_COMPLETION_DEBOUNCE,
                    completion: Some(CompletionRequestOptions {
                        trigger_kind: 3,
                        trigger_character: None,
                        incomplete_instances: Some(instances),
                    }),
                },
            );
        } else if completes_word || completion_trigger.is_some() {
            let trigger_kind = if completion_trigger.is_some() { 2 } else { 1 };
            self.pending_completion.insert(
                doc_id,
                ScheduledRequest {
                    generation,
                    due: now + AUTO_COMPLETION_DEBOUNCE,
                    completion: Some(CompletionRequestOptions {
                        trigger_kind,
                        trigger_character: completion_trigger,
                        incomplete_instances: None,
                    }),
                },
            );
        } else {
            self.pending_completion.remove(&doc_id);
        }

        let configured_signature_triggers: HashSet<String> = self
            .feature_instances(doc_id, LspFeature::SignatureHelp)
            .iter()
            .filter_map(|key| self.instances.get(key))
            .filter_map(|runtime| runtime.capabilities.as_ref())
            .flat_map(|capabilities| {
                capabilities
                    .signature_help_trigger_characters
                    .iter()
                    .cloned()
            })
            .collect();
        let signature_trigger =
            previous
                .map(|character| character.to_string())
                .filter(|character| {
                    character != ")"
                        && (character == "("
                            || character == ","
                            || configured_signature_triggers.contains(character))
                });
        if signature_trigger.is_some() {
            self.pending_signature.insert(
                doc_id,
                ScheduledRequest {
                    generation,
                    due: now + AUTO_SIGNATURE_DEBOUNCE,
                    completion: None,
                },
            );
        }
        output
    }

    fn dispatch_due_requests(&mut self, ctx: &PluginContext) {
        let now = Instant::now();
        let due_completion: Vec<DocumentId> = self
            .pending_completion
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_completion {
            let Some(request) = self.pending_completion.remove(&doc_id) else {
                continue;
            };
            if ctx
                .document(doc_id)
                .is_some_and(|document| document.version == request.generation)
            {
                let _ =
                    self.request_feature(doc_id, LspFeature::Completion, ctx, request.completion);
            }
        }

        let due_signature: Vec<DocumentId> = self
            .pending_signature
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_signature {
            let Some(request) = self.pending_signature.remove(&doc_id) else {
                continue;
            };
            if ctx
                .document(doc_id)
                .is_some_and(|document| document.version == request.generation)
            {
                let _ = self.request_feature(doc_id, LspFeature::SignatureHelp, ctx, None);
            }
        }

        let due_inlay_hints: Vec<DocumentId> = self
            .pending_inlay_hint
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_inlay_hints {
            let Some(request) = self.pending_inlay_hint.remove(&doc_id) else {
                continue;
            };
            if self.inlay_hints_enabled
                && ctx
                    .document(doc_id)
                    .is_some_and(|document| document.version == request.generation)
            {
                let _ = self.request_feature(doc_id, LspFeature::InlayHints, ctx, None);
            }
        }

        let due_document_highlights: Vec<DocumentId> = self
            .pending_document_highlight
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_document_highlights {
            let Some(request) = self.pending_document_highlight.remove(&doc_id) else {
                continue;
            };
            if self.document_highlights_enabled
                && ctx
                    .document(doc_id)
                    .is_some_and(|document| document.version == request.generation)
            {
                let _ = self.request_feature(doc_id, LspFeature::DocumentHighlights, ctx, None);
            }
        }

        let due_document_colors: Vec<DocumentId> = self
            .pending_document_color
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_document_colors {
            let Some(request) = self.pending_document_color.remove(&doc_id) else {
                continue;
            };
            if ctx
                .document(doc_id)
                .is_some_and(|document| document.version == request.generation)
            {
                let _ = self.request_feature(doc_id, LspFeature::DocumentColors, ctx, None);
            }
        }

        let due_diagnostics: Vec<DocumentId> = self
            .pending_pull_diagnostics
            .iter()
            .filter(|(_, request)| request.due <= now)
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in due_diagnostics {
            let Some(request) = self.pending_pull_diagnostics.remove(&doc_id) else {
                continue;
            };
            if ctx
                .document(doc_id)
                .is_some_and(|document| document.version == request.generation)
            {
                let _ = self.request_feature(doc_id, LspFeature::PullDiagnostics, ctx, None);
            }
        }
    }

    fn response_is_current(ctx: &PluginContext, request_context: &LspRequestContext) -> bool {
        let Some(uri) = request_context.uri.as_deref() else {
            return false;
        };
        let document = ctx.editor().active_buffer();
        if document.version != request_context.generation
            || document
                .file_path
                .as_deref()
                .and_then(path_to_file_uri)
                .as_deref()
                != Some(uri)
        {
            return false;
        }

        if let Some(expected_range) = request_context.range {
            if expected_range.start == expected_range.end {
                let (line, character_utf16) = document.cursor_position_utf16();
                return expected_range.start.line == line as usize
                    && expected_range.start.character_utf16 == character_utf16 as usize;
            }
            let current_range = document.selection_range().and_then(|(start, end)| {
                let position = |char_index: usize| {
                    let line = document.rope.char_to_line(char_index);
                    let line_start = document.rope.line_to_char(line);
                    crate::core::lsp_types::LspPosition {
                        line,
                        character_utf16: document.char_col_to_utf16(line, char_index - line_start),
                    }
                };
                (start < end).then(|| crate::core::lsp_types::LspRange {
                    start: position(start),
                    end: position(end),
                })
            });
            return current_range == Some(expected_range)
                && request_context.line.is_none()
                && request_context.character_utf16.is_none();
        }

        match (request_context.line, request_context.character_utf16) {
            (Some(line), Some(character_utf16)) => {
                document.cursor_position_utf16() == (line, character_utf16)
            }
            (None, None) => true,
            _ => false,
        }
    }

    fn completion_request_context(context: &LspCompletionContext) -> LspRequestContext {
        LspRequestContext::document_position(
            context.uri.clone(),
            context.generation,
            context.line,
            context.character_utf16,
        )
    }

    fn request_completion_resolve(
        &mut self,
        context: &LspCompletionContext,
        item: &LspCompletionItem,
        accept_after_resolve: bool,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        if !Self::response_is_current(ctx, &Self::completion_request_context(context)) {
            return vec![PluginOutput::CloseLspCompletion];
        }
        let Some(source_server) = item.source_server.as_ref() else {
            return if accept_after_resolve {
                vec![PluginOutput::ApplyResolvedLspCompletion {
                    context: context.clone(),
                    item: Box::new(item.clone()),
                }]
            } else {
                Vec::new()
            };
        };
        let cache_key = (
            context.uri.clone(),
            context.generation,
            context.line,
            context.character_utf16,
        );
        let candidate_is_current = self.completion_cache.get(&cache_key).is_some_and(|items| {
            items.iter().any(|cached| {
                cached.candidate_id == item.candidate_id
                    && cached.source_server.as_ref() == Some(source_server)
            })
        });
        if !candidate_is_current {
            return vec![PluginOutput::CloseLspCompletion];
        }
        if item.resolved || !item.resolve_available {
            return if accept_after_resolve {
                vec![PluginOutput::ApplyResolvedLspCompletion {
                    context: context.clone(),
                    item: Box::new(item.clone()),
                }]
            } else {
                Vec::new()
            };
        }
        if self
            .completion_resolve_pending
            .contains_key(&item.candidate_id)
        {
            if accept_after_resolve {
                self.completion_accept_after_resolve
                    .insert(item.candidate_id);
            }
            return Vec::new();
        }

        let key = ServerInstanceKey::from_public(source_server);
        let supports_resolve = self
            .instances
            .get(&key)
            .and_then(|runtime| runtime.capabilities.as_ref())
            .is_some_and(|capabilities| capabilities.completion_resolve);
        let sent = supports_resolve
            && self
                .instances
                .get(&key)
                .and_then(|runtime| runtime.handle.as_ref())
                .is_some_and(|handle| {
                    handle
                        .command_tx
                        .send(LspClientCommand::RequestCompletionResolve {
                            item: Box::new(item.clone()),
                            context: context.clone(),
                        })
                        .is_ok()
                });
        if !sent {
            return vec![PluginOutput::Message(
                "Failed to resolve the selected LSP completion".to_string(),
            )];
        }
        self.completion_resolve_pending
            .insert(item.candidate_id, context.clone());
        if accept_after_resolve {
            self.completion_accept_after_resolve
                .insert(item.candidate_id);
        }
        Vec::new()
    }

    fn dismiss_completion_session(&mut self, context: &LspCompletionContext) {
        self.dismissed_completion_contexts
            .insert(context.uri.clone(), context.clone());
        let pending_docs = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.uri == context.uri)
            .map(|(doc_id, _)| *doc_id)
            .collect::<Vec<_>>();
        for doc_id in pending_docs {
            self.pending_completion.remove(&doc_id);
        }
        if self
            .incomplete_completion_sessions
            .get(&context.uri)
            .is_some_and(|session| session.context == *context)
        {
            self.incomplete_completion_sessions.remove(&context.uri);
        }
        self.completion_cache.remove(&(
            context.uri.clone(),
            context.generation,
            context.line,
            context.character_utf16,
        ));
        let pending_candidates: HashSet<_> = self
            .completion_resolve_pending
            .iter()
            .filter(|(_, pending_context)| *pending_context == context)
            .map(|(candidate_id, _)| *candidate_id)
            .collect();
        self.completion_resolve_pending
            .retain(|candidate_id, _| !pending_candidates.contains(candidate_id));
        self.completion_accept_after_resolve
            .retain(|candidate_id| !pending_candidates.contains(candidate_id));
    }

    /// Drop completion state that cannot survive an LSP process boundary. A
    /// restarted server has no knowledge of the old incomplete list or pending
    /// resolve requests, so keeping either would make trigger kind 3 and Enter
    /// refer to a session that no longer exists.
    fn clear_instance_completion_state(&mut self, key: &ServerInstanceKey) -> bool {
        let affected: Vec<(DocumentId, String)> = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.instances.contains(key))
            .map(|(doc_id, binding)| (*doc_id, binding.uri.clone()))
            .collect();
        if affected.is_empty() {
            return false;
        }
        let uris: HashSet<_> = affected.iter().map(|(_, uri)| uri.clone()).collect();
        for (doc_id, _) in &affected {
            self.pending_completion.remove(doc_id);
        }
        self.completion_cache
            .retain(|(uri, _, _, _), _| !uris.contains(uri));
        self.incomplete_completion_sessions
            .retain(|uri, _| !uris.contains(uri));
        let pending_candidates: HashSet<_> = self
            .completion_resolve_pending
            .iter()
            .filter(|(_, context)| uris.contains(&context.uri))
            .map(|(candidate_id, _)| *candidate_id)
            .collect();
        self.completion_resolve_pending
            .retain(|candidate_id, _| !pending_candidates.contains(candidate_id));
        self.completion_accept_after_resolve
            .retain(|candidate_id| !pending_candidates.contains(candidate_id));
        true
    }

    fn clear_invalid_completion_sessions(&mut self, ctx: &PluginContext) -> bool {
        let document = ctx.editor().active_buffer();
        let active_uri = document.file_path.as_deref().and_then(path_to_file_uri);
        let active_context = active_uri.as_ref().map(|uri| {
            let (line, character_utf16) = document.cursor_position_utf16();
            LspCompletionContext {
                uri: uri.clone(),
                generation: document.version,
                line,
                character_utf16,
            }
        });
        let invalid: Vec<_> = self
            .incomplete_completion_sessions
            .values()
            .filter(|session| {
                ctx.editor().mode != Mode::Insert
                    || active_context.as_ref() != Some(&session.context)
            })
            .map(|session| session.context.clone())
            .collect();
        for context in &invalid {
            self.dismiss_completion_session(context);
        }
        !invalid.is_empty()
    }

    fn stamp_workspace_edit_versions(
        &self,
        key: &ServerInstanceKey,
        edit: &mut crate::core::lsp_types::LspWorkspaceEdit,
    ) {
        for change in &mut edit.document_changes {
            let crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(document_edit) = change
            else {
                continue;
            };
            let Some(wire_version) = document_edit.text_document.version else {
                continue;
            };
            document_edit.text_document.editor_generation = self
                .wire_generations
                .get(&(key.clone(), document_edit.text_document.uri.clone()))
                .filter(|(known_version, _)| *known_version == wire_version)
                .map(|(_, generation)| *generation);
        }
    }

    fn default_rename_placeholder(document: &crate::core::document::Document) -> String {
        let cursor = document.cursor().min(document.rope.len_chars());
        let is_word =
            |character: char| character.is_alphanumeric() || matches!(character, '_' | '$');
        let mut start = cursor;
        while start > 0 && is_word(document.rope.char(start - 1)) {
            start -= 1;
        }
        let mut end = cursor;
        while end < document.rope.len_chars() && is_word(document.rope.char(end)) {
            end += 1;
        }
        document.rope.slice(start..end).to_string()
    }

    fn code_action_range(
        document: &crate::core::document::Document,
    ) -> crate::core::lsp_types::LspRange {
        let to_position = |char_index: usize| {
            let line = document
                .rope
                .char_to_line(char_index.min(document.rope.len_chars()));
            let line_start = document.rope.line_to_char(line);
            crate::core::lsp_types::LspPosition {
                line,
                character_utf16: document.char_col_to_utf16(line, char_index - line_start),
            }
        };
        if let Some((start, end)) = document.selection_range() {
            return crate::core::lsp_types::LspRange {
                start: to_position(start),
                end: to_position(end),
            };
        }
        let cursor = to_position(document.cursor());
        crate::core::lsp_types::LspRange {
            start: cursor,
            end: cursor,
        }
    }

    fn document_response_is_current(
        ctx: &PluginContext,
        request_context: &LspRequestContext,
    ) -> bool {
        let Some(uri) = request_context.uri.as_deref() else {
            return false;
        };
        let document = ctx.editor().active_buffer();
        document.version == request_context.generation
            && document
                .file_path
                .as_deref()
                .and_then(path_to_file_uri)
                .as_deref()
                == Some(uri)
    }

    fn inlay_response_is_current(ctx: &PluginContext, request_context: &LspRequestContext) -> bool {
        Self::document_response_is_current(ctx, request_context)
            && request_context.range == Some(inlay_hint_range(ctx.editor().active_buffer()))
    }

    fn restart_instance(&mut self, key: &ServerInstanceKey) -> bool {
        self.ensure_instance_exists(key);
        self.refresh_missing_executable(key);
        let Some(config) = self.server_configs.get(key.definition_index).cloned() else {
            return false;
        };
        let Some(runtime) = self.instances.get_mut(key) else {
            return false;
        };
        if runtime.state == RuntimeState::MissingExecutable {
            return false;
        }
        let Some(handle) = runtime.handle.as_ref() else {
            return false;
        };
        let was_started = matches!(
            runtime.state,
            RuntimeState::Starting | RuntimeState::Running
        );
        if was_started {
            let _ = handle.command_tx.send(LspClientCommand::Stop);
        }
        if handle
            .command_tx
            .send(LspClientCommand::Start {
                project_root: key.root.clone(),
                command: config.command,
                args: config.args,
                environment: config.environment,
                initialization_options: config.initialization_options,
                timeout_secs: config.timeout_secs,
            })
            .is_err()
        {
            return false;
        }
        runtime.state = RuntimeState::Starting;
        runtime.capabilities = None;
        runtime.retry_after = None;
        runtime.expecting_restart_stop = was_started;
        true
    }

    fn health_message(&mut self, doc_id: DocumentId, ctx: &PluginContext) -> String {
        self.rebind_document(doc_id, ctx);
        let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
            return "LSP health: no file-backed supported language".to_string();
        };
        if binding.instances.is_empty() {
            return format!(
                "LSP health: language={} wire={} servers=none",
                binding.internal_language_id, binding.wire_language_id
            );
        }

        let mut servers = Vec::new();
        for key in &binding.instances {
            self.refresh_missing_executable(key);
            let Some(config) = self.server_configs.get(key.definition_index) else {
                continue;
            };
            let Some(runtime) = self.instances.get(key) else {
                continue;
            };
            let policy = binding
                .feature_policies
                .get(key)
                .cloned()
                .unwrap_or_default();
            let state = match runtime.state {
                RuntimeState::MissingExecutable => "missing executable",
                RuntimeState::Stopped => "stopped",
                RuntimeState::Starting => "starting",
                RuntimeState::Running => "running",
            };
            let features = runtime
                .capabilities
                .as_ref()
                .map(|capabilities| {
                    let mut features = Vec::new();
                    if capabilities.completion && policy.allows(LspFeature::Completion) {
                        features.push("completion");
                    }
                    if capabilities.hover && policy.allows(LspFeature::Hover) {
                        features.push("hover");
                    }
                    if capabilities.signature_help && policy.allows(LspFeature::SignatureHelp) {
                        features.push("signature-help");
                    }
                    if capabilities.definition && policy.allows(LspFeature::Definition) {
                        features.push("goto-definition");
                    }
                    if capabilities.declaration && policy.allows(LspFeature::Declaration) {
                        features.push("goto-declaration");
                    }
                    if capabilities.type_definition && policy.allows(LspFeature::TypeDefinition) {
                        features.push("goto-type-definition");
                    }
                    if capabilities.implementation && policy.allows(LspFeature::Implementation) {
                        features.push("goto-implementation");
                    }
                    if capabilities.references && policy.allows(LspFeature::References) {
                        features.push("goto-reference");
                    }
                    if capabilities.document_symbols && policy.allows(LspFeature::DocumentSymbols) {
                        features.push("document-symbols");
                    }
                    if capabilities.workspace_symbols && policy.allows(LspFeature::WorkspaceSymbols)
                    {
                        features.push("workspace-symbols");
                    }
                    if capabilities.inlay_hints && policy.allows(LspFeature::InlayHints) {
                        features.push("inlay-hints");
                    }
                    if capabilities.document_highlight
                        && policy.allows(LspFeature::DocumentHighlights)
                    {
                        features.push("document-highlight");
                    }
                    if capabilities.document_color && policy.allows(LspFeature::DocumentColors) {
                        features.push("document-colors");
                    }
                    if capabilities.document_link && policy.allows(LspFeature::DocumentLinks) {
                        features.push("document-links");
                    }
                    if capabilities.pull_diagnostics && policy.allows(LspFeature::PullDiagnostics) {
                        features.push("pull-diagnostics");
                    }
                    features.join(",")
                })
                .filter(|features| !features.is_empty())
                .unwrap_or_else(|| "capabilities pending".to_string());
            servers.push(format!(
                "{} command={} root={} state={} features={} filter={}",
                config.id,
                config.command,
                key.root.display(),
                state,
                features,
                policy.description()
            ));
        }
        let mut message = format!(
            "LSP health: language={} wire={} | {}",
            binding.internal_language_id,
            binding.wire_language_id,
            servers.join(" | ")
        );
        if servers
            .iter()
            .any(|server| server.contains("missing executable"))
        {
            if binding.internal_language_id == "java" {
                message.push_str(" | install a JDK and put jdtls on PATH");
            } else if matches!(
                binding.internal_language_id.as_str(),
                "javascript" | "jsx" | "typescript" | "tsx"
            ) {
                message
                    .push_str(" | install: npm install -g typescript typescript-language-server");
            } else {
                message.push_str(" | install the configured command or fix PATH");
            }
        }
        message
    }

    fn builtin_markdown_definition(
        &self,
        active_doc: &crate::core::document::Document,
        project_root: &Path,
    ) -> Option<Vec<PluginOutput>> {
        let path = active_doc.file_path.as_ref()?;
        let is_markdown = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
            });
        if !is_markdown {
            return None;
        }
        let resolved = if let Some(target) = complete_link_target_at_cursor(active_doc) {
            resolve_link_target(&target.target, path, project_root)?
        } else if let Some(url) = bare_url_at_cursor(active_doc) {
            ResolvedTarget::Url(url)
        } else {
            return None;
        };
        Some(match resolved {
            ResolvedTarget::Url(url) => vec![PluginOutput::OpenUrl(url)],
            ResolvedTarget::LocalPath(path) => vec![PluginOutput::OpenFileAtLsp {
                path,
                line: 0,
                character_utf16: 0,
            }],
        })
    }

    fn references_outputs(locations: &[LspLocation]) -> Vec<PluginOutput> {
        Self::locations_outputs("LSP: Find References", locations, "No references found")
    }

    fn finish_reference_request(
        &mut self,
        request_key: &(String, u64),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.reference_requests.remove(request_key) else {
            return Vec::new();
        };
        if !Self::response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending.locations.sort_by(|left, right| {
            left.uri
                .cmp(&right.uri)
                .then_with(|| left.line.cmp(&right.line))
                .then_with(|| left.character_utf16.cmp(&right.character_utf16))
        });
        Self::references_outputs(&pending.locations)
    }

    fn finish_symbol_request(
        &mut self,
        request_key: &(String, u64, bool),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.symbol_requests.remove(request_key) else {
            return Vec::new();
        };
        if !Self::document_response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending.symbols.sort_by(|left, right| {
            left.uri
                .cmp(&right.uri)
                .then_with(|| left.selection_range.cmp(&right.selection_range))
                .then_with(|| left.depth.cmp(&right.depth))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.kind.cmp(&right.kind))
                .then_with(|| left.detail.cmp(&right.detail))
                .then_with(|| left.container_name.cmp(&right.container_name))
        });
        Self::symbols_output(
            if request_key.2 {
                "LSP: Workspace Symbols"
            } else {
                "LSP: Document Symbols"
            },
            pending.symbols,
        )
    }

    fn finish_inlay_hint_request(
        &mut self,
        request_key: &(String, u64, crate::core::lsp_types::LspRange),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.inlay_hint_requests.remove(request_key) else {
            return Vec::new();
        };
        if !self.inlay_hints_enabled || !Self::inlay_response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending.hints.sort_by(|left, right| {
            left.position
                .cmp(&right.position)
                .then_with(|| left.label.cmp(&right.label))
                .then_with(|| left.kind.cmp(&right.kind))
                .then_with(|| left.tooltip.cmp(&right.tooltip))
                .then_with(|| left.padding_left.cmp(&right.padding_left))
                .then_with(|| left.padding_right.cmp(&right.padding_right))
        });
        pending
            .hints
            .dedup_by(|left, right| left.position == right.position && left.label == right.label);
        vec![PluginOutput::SetLspInlayHints {
            uri: request_key.0.clone(),
            generation: request_key.1,
            hints: pending.hints,
        }]
    }

    fn finish_document_highlight_request(
        &mut self,
        request_key: &(String, u64, u32, u32),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.document_highlight_requests.remove(request_key) else {
            return Vec::new();
        };
        if !self.document_highlights_enabled || !Self::response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending
            .highlights
            .sort_by_key(|highlight| (highlight.range.start, highlight.range.end, highlight.kind));
        pending.highlights.dedup();
        vec![PluginOutput::SetLspDocumentHighlights {
            context: pending.context,
            highlights: pending.highlights,
        }]
    }

    fn finish_document_color_request(
        &mut self,
        request_key: &(String, u64),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.document_color_requests.remove(request_key) else {
            return Vec::new();
        };
        if !Self::document_response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending.colors.sort();
        pending.colors.dedup();
        vec![PluginOutput::SetLspDocumentColors {
            uri: request_key.0.clone(),
            generation: request_key.1,
            colors: pending.colors,
        }]
    }

    fn finish_code_action_request(
        &mut self,
        request_key: &(String, u64, crate::core::lsp_types::LspRange),
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let Some(mut pending) = self.code_action_requests.remove(request_key) else {
            return Vec::new();
        };
        if !Self::response_is_current(ctx, &pending.context) {
            return Vec::new();
        }
        pending.actions.sort_by(|left, right| {
            right
                .action
                .is_preferred
                .cmp(&left.action.is_preferred)
                .then_with(|| left.action.title.cmp(&right.action.title))
                .then_with(|| {
                    left.server
                        .definition_index
                        .cmp(&right.server.definition_index)
                })
                .then_with(|| left.server.root.cmp(&right.server.root))
        });
        if pending.actions.is_empty() {
            vec![PluginOutput::Message(
                "No code actions available".to_string(),
            )]
        } else {
            vec![PluginOutput::ShowLspCodeActions(pending.actions)]
        }
    }

    fn symbol_kind_name(kind: Option<u32>) -> &'static str {
        match kind {
            Some(2) => "module",
            Some(3) => "namespace",
            Some(5) => "class",
            Some(6) => "method",
            Some(7) => "property",
            Some(8) => "field",
            Some(9) => "constructor",
            Some(10) => "enum",
            Some(11) => "interface",
            Some(12) => "function",
            Some(13) => "variable",
            Some(14) => "constant",
            Some(22) => "enum-member",
            Some(23) => "struct",
            Some(26) => "type-parameter",
            _ => "symbol",
        }
    }

    fn symbols_output(caller_label: &str, symbols: Vec<LspSymbol>) -> Vec<PluginOutput> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for symbol in symbols {
            let Some(path) = file_uri_to_path(&symbol.uri) else {
                continue;
            };
            let position = symbol.selection_range.start;
            if !seen.insert((
                path.clone(),
                position.line,
                position.character_utf16,
                symbol.name.clone(),
            )) {
                continue;
            }
            let indent = "  ".repeat(symbol.depth.min(16));
            let container = symbol
                .container_name
                .as_deref()
                .map(|container| format!(" — {container}"))
                .unwrap_or_default();
            let detail = symbol
                .detail
                .as_deref()
                .filter(|detail| !detail.is_empty())
                .map(|detail| format!("  {detail}"))
                .unwrap_or_default();
            entries.push(LspSymbolPickerEntry {
                label: format!(
                    "{indent}{} [{}]{detail}{container}",
                    symbol.name,
                    Self::symbol_kind_name(symbol.kind),
                ),
                path,
                line: position.line,
                character_utf16: position.character_utf16,
            });
        }
        if entries.is_empty() {
            vec![PluginOutput::Message("No symbols found".to_string())]
        } else {
            vec![PluginOutput::OpenLspSymbolPicker {
                caller_label: caller_label.to_string(),
                entries,
            }]
        }
    }

    fn locations_outputs(
        caller_label: &str,
        locations: &[LspLocation],
        empty_message: &str,
    ) -> Vec<PluginOutput> {
        let mut deduped = Vec::new();
        let mut seen = HashSet::new();
        for location in locations {
            let Some(path) = file_uri_to_path(&location.uri) else {
                continue;
            };
            if seen.insert((path.clone(), location.line, location.character_utf16)) {
                deduped.push(LspPickerLocation {
                    path,
                    line: location.line,
                    character_utf16: location.character_utf16,
                });
            }
        }
        match deduped.len() {
            0 => vec![PluginOutput::Message(empty_message.to_string())],
            1 => {
                let location = &deduped[0];
                vec![PluginOutput::OpenFileAtLsp {
                    path: location.path.clone(),
                    line: location.line,
                    character_utf16: location.character_utf16,
                }]
            }
            _ => vec![PluginOutput::OpenLspReferencesPicker {
                caller_label: caller_label.to_string(),
                locations: deduped,
            }],
        }
    }

    fn diagnostics_for_instance_uri(
        &self,
        key: &ServerInstanceKey,
        uri: &str,
    ) -> Vec<LspDiagnostic> {
        let lookup = (key.clone(), uri.to_string());
        let mut diagnostics = Vec::new();
        let mut seen = HashSet::new();
        for published in [
            self.diagnostics_by_instance.get(&lookup),
            self.pull_diagnostics_by_instance.get(&lookup),
        ]
        .into_iter()
        .flatten()
        {
            for diagnostic in &published.diagnostics {
                if seen.insert(diagnostic_identity(diagnostic)) {
                    diagnostics.push(diagnostic.clone());
                }
            }
        }
        diagnostics
    }

    fn diagnostics_for_uri(&self, uri: &str) -> Vec<LspDiagnostic> {
        let (_, mut diagnostics) = self.merged_diagnostics_for_uri(uri);
        diagnostics.sort_by_key(|diagnostic| {
            (
                diagnostic.range.start.line,
                diagnostic.range.start.character_utf16,
                std::cmp::Reverse(diagnostic.severity.rank()),
            )
        });
        diagnostics
    }

    fn diagnostic_picker_entry(
        path: PathBuf,
        diagnostic: &LspDiagnostic,
    ) -> LspDiagnosticPickerEntry {
        let mut detail_lines = vec![diagnostic.display_message()];
        if let Some(href) = diagnostic.code_description_href.as_deref() {
            detail_lines.push(format!("code documentation: {href}"));
        }
        detail_lines.extend(diagnostic.related_information.iter().map(|related| {
            let related_path = file_uri_to_path(&related.uri)
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_else(|| related.uri.clone());
            format!(
                "related: {}:{}:{}: {}",
                related_path,
                related.range.start.line + 1,
                related.range.start.character_utf16 + 1,
                related.message
            )
        }));
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("[unknown]")
            .to_string();
        LspDiagnosticPickerEntry {
            path,
            line: diagnostic.range.start.line,
            character_utf16: diagnostic.range.start.character_utf16,
            label: format!(
                "{}:{}:{}  {}",
                file,
                diagnostic.range.start.line + 1,
                diagnostic.range.start.character_utf16 + 1,
                diagnostic.display_message()
            ),
            detail_lines,
        }
    }

    fn diagnostic_outputs(
        &self,
        command_id: &str,
        active_uri: Option<&str>,
        cursor: (u32, u32),
    ) -> Vec<PluginOutput> {
        let document_entries = || {
            let Some(uri) = active_uri else {
                return Vec::new();
            };
            let Some(path) = file_uri_to_path(uri) else {
                return Vec::new();
            };
            self.diagnostics_for_uri(uri)
                .iter()
                .map(|diagnostic| Self::diagnostic_picker_entry(path.clone(), diagnostic))
                .collect::<Vec<_>>()
        };

        match command_id {
            "lsp.diagnostic_next" | "lsp.diagnostic_previous" => {
                let entries = document_entries();
                if entries.is_empty() {
                    return vec![PluginOutput::Message("No document diagnostics".to_string())];
                }
                let current = (cursor.0 as usize, cursor.1 as usize);
                let entry = if command_id == "lsp.diagnostic_next" {
                    entries
                        .iter()
                        .find(|entry| (entry.line, entry.character_utf16) > current)
                        .unwrap_or(&entries[0])
                } else {
                    entries
                        .iter()
                        .rev()
                        .find(|entry| (entry.line, entry.character_utf16) < current)
                        .unwrap_or_else(|| entries.last().expect("non-empty diagnostics"))
                };
                vec![PluginOutput::OpenFileAtLsp {
                    path: entry.path.clone(),
                    line: entry.line,
                    character_utf16: entry.character_utf16,
                }]
            }
            "lsp.diagnostics_document" => {
                let diagnostics = document_entries();
                if diagnostics.is_empty() {
                    vec![PluginOutput::Message("No document diagnostics".to_string())]
                } else {
                    vec![PluginOutput::OpenLspDiagnosticsPicker {
                        caller_label: "LSP: Document Diagnostics".to_string(),
                        diagnostics,
                    }]
                }
            }
            "lsp.diagnostics_workspace" => {
                let mut diagnostics = Vec::new();
                let mut seen = HashSet::new();
                for (_, uri) in self
                    .diagnostics_by_instance
                    .keys()
                    .chain(self.pull_diagnostics_by_instance.keys())
                {
                    if !seen.insert(uri.clone()) {
                        continue;
                    }
                    let Some(path) = file_uri_to_path(uri) else {
                        continue;
                    };
                    diagnostics.extend(
                        self.diagnostics_for_uri(uri).iter().map(|diagnostic| {
                            Self::diagnostic_picker_entry(path.clone(), diagnostic)
                        }),
                    );
                }
                diagnostics.sort_by(|left, right| {
                    left.path
                        .cmp(&right.path)
                        .then(left.line.cmp(&right.line))
                        .then(left.character_utf16.cmp(&right.character_utf16))
                });
                if diagnostics.is_empty() {
                    vec![PluginOutput::Message(
                        "No workspace diagnostics".to_string(),
                    )]
                } else {
                    vec![PluginOutput::OpenLspDiagnosticsPicker {
                        caller_label: "LSP: Workspace Diagnostics".to_string(),
                        diagnostics,
                    }]
                }
            }
            _ => Vec::new(),
        }
    }

    fn merged_diagnostics_for_uri(&self, uri: &str) -> (Option<i64>, Vec<LspDiagnostic>) {
        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        let mut version = None;
        for key in &self.instance_order {
            for published in [
                self.diagnostics_by_instance
                    .get(&(key.clone(), uri.to_string())),
                self.pull_diagnostics_by_instance
                    .get(&(key.clone(), uri.to_string())),
            ]
            .into_iter()
            .flatten()
            {
                version = match (version, published.version) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    (None, value) | (value, None) => value,
                };
                for diagnostic in &published.diagnostics {
                    if seen.insert(diagnostic_identity(diagnostic)) {
                        merged.push(diagnostic.clone());
                    }
                }
            }
        }
        (version, merged)
    }

    fn reopen_documents_for_instance(&mut self, key: &ServerInstanceKey) {
        let documents: Vec<DocumentId> = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.instances.contains(key))
            .map(|(doc_id, _)| *doc_id)
            .collect();
        for doc_id in documents {
            self.dirty_docs.insert(doc_id);
            self.last_inlay_view.remove(&doc_id);
        }
    }

    /// Release one provider from every in-flight merged request. Only requests
    /// that actually included this runtime are affected; stopping an unrelated
    /// server must never complete another document's aggregate. Requests whose
    /// final provider disappears still publish the results already returned by
    /// the remaining providers (subject to the normal stale-response gates).
    fn release_pending_aggregates_for_instance(
        &mut self,
        key: &ServerInstanceKey,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let completed_references = self
            .reference_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();
        let completed_symbols = self
            .symbol_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();
        let completed_inlay_hints = self
            .inlay_hint_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();
        let completed_highlights = self
            .document_highlight_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();
        let completed_colors = self
            .document_color_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();
        let completed_code_actions = self
            .code_action_requests
            .iter_mut()
            .filter_map(|(request_key, pending)| {
                (pending.pending.remove(key) && pending.pending.is_empty())
                    .then(|| request_key.clone())
            })
            .collect::<Vec<_>>();

        let mut output = Vec::new();
        for request_key in completed_references {
            output.extend(self.finish_reference_request(&request_key, ctx));
        }
        for request_key in completed_symbols {
            output.extend(self.finish_symbol_request(&request_key, ctx));
        }
        for request_key in completed_inlay_hints {
            output.extend(self.finish_inlay_hint_request(&request_key, ctx));
        }
        for request_key in completed_highlights {
            output.extend(self.finish_document_highlight_request(&request_key, ctx));
        }
        for request_key in completed_colors {
            output.extend(self.finish_document_color_request(&request_key, ctx));
        }
        for request_key in completed_code_actions {
            output.extend(self.finish_code_action_request(&request_key, ctx));
        }
        output
    }

    fn clear_instance_diagnostics(&mut self, key: &ServerInstanceKey) -> Vec<PluginOutput> {
        let mut uris: Vec<String> = self
            .diagnostics_by_instance
            .keys()
            .filter(|(instance, _)| instance == key)
            .map(|(_, uri)| uri.clone())
            .collect();
        uris.extend(
            self.pull_diagnostics_by_instance
                .keys()
                .filter(|(instance, _)| instance == key)
                .map(|(_, uri)| uri.clone()),
        );
        uris.sort();
        uris.dedup();
        self.diagnostics_by_instance
            .retain(|(instance, _), _| instance != key);
        self.pull_diagnostics_by_instance
            .retain(|(instance, _), _| instance != key);
        let mut output = Vec::new();
        for uri in uris {
            if let Some(path) = file_uri_to_path(&uri) {
                let (version, remaining) = self.merged_diagnostics_for_uri(&uri);
                if remaining.is_empty() {
                    output.push(PluginOutput::ClearDiagnostics { path });
                } else {
                    output.push(PluginOutput::SetDiagnostics {
                        path,
                        version,
                        diagnostics: remaining,
                    });
                }
            }
        }
        output
    }

    fn clear_instance_inlay_hints(&mut self, key: &ServerInstanceKey) -> Vec<PluginOutput> {
        let affected = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.instances.contains(key))
            .map(|(doc_id, binding)| (*doc_id, binding.uri.clone()))
            .collect::<Vec<_>>();
        let mut output = Vec::new();
        let mut seen = HashSet::new();
        for (doc_id, uri) in affected {
            self.pending_inlay_hint.remove(&doc_id);
            self.last_inlay_view.remove(&doc_id);
            if seen.insert(uri.clone()) {
                output.push(PluginOutput::ClearLspInlayHints { uri });
            }
        }
        output
    }

    fn clear_instance_document_highlights(&mut self, key: &ServerInstanceKey) -> Vec<PluginOutput> {
        let affected = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.instances.contains(key))
            .map(|(doc_id, binding)| (*doc_id, binding.uri.clone()))
            .collect::<Vec<_>>();
        let mut output = Vec::new();
        let mut seen = HashSet::new();
        for (doc_id, uri) in affected {
            self.pending_document_highlight.remove(&doc_id);
            if seen.insert(uri.clone()) {
                output.push(PluginOutput::ClearLspDocumentHighlights { uri });
            }
        }
        self.last_document_highlight_cursor = None;
        output
    }

    fn clear_instance_document_colors(&mut self, key: &ServerInstanceKey) -> Vec<PluginOutput> {
        let affected = self
            .doc_bindings
            .iter()
            .filter(|(_, binding)| binding.instances.contains(key))
            .map(|(doc_id, binding)| (*doc_id, binding.uri.clone()))
            .collect::<Vec<_>>();
        let mut output = Vec::new();
        let mut seen = HashSet::new();
        for (doc_id, uri) in affected {
            self.pending_document_color.remove(&doc_id);
            if seen.insert(uri.clone()) {
                output.push(PluginOutput::ClearLspDocumentColors { uri });
            }
        }
        output
    }

    fn fail_format_saves_for_instance(
        &mut self,
        key: &ServerInstanceKey,
        message: &str,
    ) -> Vec<PluginOutput> {
        let failed = self
            .pending_format_before_save
            .iter()
            .filter(|(_, pending)| &pending.server == key)
            .map(|(token, pending)| (*token, pending.context.clone()))
            .collect::<Vec<_>>();
        failed
            .into_iter()
            .filter_map(|(token, context)| {
                self.pending_format_before_save.remove(&token)?;
                Some(PluginOutput::FinishLspFormatBeforeSave {
                    context,
                    edit: None,
                    error: Some(message.to_string()),
                })
            })
            .collect()
    }

    fn handle_instance_event(
        &mut self,
        key: &ServerInstanceKey,
        event: LspClientEvent,
        ctx: &PluginContext,
    ) -> Vec<PluginOutput> {
        let server_id = self
            .server_configs
            .get(key.definition_index)
            .map(|config| config.id.clone())
            .unwrap_or_else(|| "unknown".to_string());
        match event {
            LspClientEvent::Started { capabilities } => {
                if let Some(runtime) = self.instances.get_mut(key) {
                    runtime.state = RuntimeState::Running;
                    runtime.capabilities = Some(capabilities);
                    runtime.retry_after = None;
                }
                self.reopen_documents_for_instance(key);
                for (doc_id, binding) in &self.doc_bindings {
                    if binding.instances.contains(key)
                        && binding
                            .feature_policies
                            .get(key)
                            .is_none_or(|policy| policy.allows(LspFeature::PullDiagnostics))
                        && let Some(document) = ctx.document(*doc_id)
                    {
                        self.pending_pull_diagnostics.insert(
                            *doc_id,
                            ScheduledRequest {
                                generation: document.version,
                                due: Instant::now(),
                                completion: None,
                            },
                        );
                    }
                }
                debug_log!(
                    ctx.config(),
                    "lsp: started server={} root={}",
                    server_id,
                    key.root.display()
                );
                Vec::new()
            }
            LspClientEvent::Stopped => {
                let already_failed = self.instances.get(key).is_some_and(|runtime| {
                    runtime.state == RuntimeState::Stopped && runtime.retry_after.is_some()
                });
                let expected_restart = self
                    .instances
                    .get(key)
                    .is_some_and(|runtime| runtime.expecting_restart_stop);
                if let Some(runtime) = self.instances.get_mut(key) {
                    runtime.expecting_restart_stop = false;
                    if !expected_restart {
                        runtime.state = RuntimeState::Stopped;
                        runtime.capabilities = None;
                    }
                }
                let mut output = self.clear_instance_diagnostics(key);
                output.extend(self.clear_instance_inlay_hints(key));
                output.extend(self.clear_instance_document_highlights(key));
                output.extend(
                    self.fail_format_saves_for_instance(key, &format!("LSP stopped ({server_id})")),
                );
                output.extend(self.clear_instance_document_colors(key));
                output.extend(self.release_pending_aggregates_for_instance(key, ctx));
                if self.clear_instance_completion_state(key) {
                    output.push(PluginOutput::CloseLspCompletion);
                }
                if expected_restart || already_failed {
                    output
                } else {
                    output.push(PluginOutput::Message(format!("LSP stopped ({server_id})")));
                    output
                }
            }
            LspClientEvent::PublishDiagnostics {
                uri,
                version,
                mut diagnostics,
            } => {
                let diagnostics_enabled = self.doc_bindings.values().any(|binding| {
                    binding.uri == uri
                        && binding.instances.contains(key)
                        && binding
                            .feature_policies
                            .get(key)
                            .is_none_or(|policy| policy.allows(LspFeature::Diagnostics))
                });
                if !diagnostics_enabled {
                    return Vec::new();
                }
                let current_generation = self.doc_bindings.iter().find_map(|(doc_id, binding)| {
                    (binding.uri == uri)
                        .then(|| ctx.document(*doc_id).map(|document| document.version))
                        .flatten()
                });
                if let Some(published_version) = version {
                    // LSP document versions are a separate, signed sequence
                    // from Document::version. Tie the wire value back to the
                    // editor generation recorded when SyncFull was queued.
                    let Some((wire_version, synced_generation)) = self
                        .wire_generations
                        .get(&(key.clone(), uri.clone()))
                        .copied()
                    else {
                        return Vec::new();
                    };
                    if published_version != wire_version
                        || current_generation != Some(synced_generation)
                    {
                        return Vec::new();
                    }
                }
                if self
                    .diagnostics_by_instance
                    .get(&(key.clone(), uri.clone()))
                    .is_some_and(|published| {
                        matches!((published.version, version), (Some(old), Some(new)) if new < old)
                    })
                {
                    return Vec::new();
                }
                for diagnostic in &mut diagnostics {
                    diagnostic.server_id = Some(server_id.clone());
                }
                self.diagnostics_by_instance.insert(
                    (key.clone(), uri.clone()),
                    PublishedDiagnostics {
                        version,
                        diagnostics,
                    },
                );
                let (version, merged) = self.merged_diagnostics_for_uri(&uri);
                let Some(path) = file_uri_to_path(&uri) else {
                    return Vec::new();
                };
                if merged.is_empty() {
                    vec![PluginOutput::ClearDiagnostics { path }]
                } else {
                    vec![PluginOutput::SetDiagnostics {
                        path,
                        version,
                        diagnostics: merged,
                    }]
                }
            }
            LspClientEvent::PullDiagnosticsResult {
                context,
                result_id: _,
                unchanged,
                mut diagnostics,
                ..
            } => {
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let current = self.doc_bindings.iter().find_map(|(doc_id, binding)| {
                    (binding.uri == uri && binding.instances.contains(key))
                        .then_some((*doc_id, binding))
                });
                let Some((doc_id, binding)) = current else {
                    return Vec::new();
                };
                if ctx.document(doc_id).map(|document| document.version) != Some(context.generation)
                    || !binding
                        .feature_policies
                        .get(key)
                        .is_none_or(|policy| policy.allows(LspFeature::PullDiagnostics))
                {
                    return Vec::new();
                }
                if unchanged {
                    return Vec::new();
                }
                let Some((wire_version, synced_generation)) = self
                    .wire_generations
                    .get(&(key.clone(), uri.clone()))
                    .copied()
                else {
                    return Vec::new();
                };
                if synced_generation != context.generation {
                    return Vec::new();
                }
                for diagnostic in &mut diagnostics {
                    diagnostic.server_id = Some(server_id.clone());
                }
                self.pull_diagnostics_by_instance.insert(
                    (key.clone(), uri.clone()),
                    PublishedDiagnostics {
                        version: Some(wire_version),
                        diagnostics,
                    },
                );
                let (version, merged) = self.merged_diagnostics_for_uri(&uri);
                let Some(path) = file_uri_to_path(&uri) else {
                    return Vec::new();
                };
                if merged.is_empty() {
                    vec![PluginOutput::ClearDiagnostics { path }]
                } else {
                    vec![PluginOutput::SetDiagnostics {
                        path,
                        version,
                        diagnostics: merged,
                    }]
                }
            }
            LspClientEvent::DiagnosticRefreshRequested => {
                for (doc_id, binding) in &self.doc_bindings {
                    if binding.instances.contains(key)
                        && binding
                            .feature_policies
                            .get(key)
                            .is_none_or(|policy| policy.allows(LspFeature::PullDiagnostics))
                        && let Some(document) = ctx.document(*doc_id)
                    {
                        self.pending_pull_diagnostics.insert(
                            *doc_id,
                            ScheduledRequest {
                                generation: document.version,
                                due: Instant::now(),
                                completion: None,
                            },
                        );
                    }
                }
                Vec::new()
            }
            LspClientEvent::HoverResult {
                context, contents, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let contents = contents.trim();
                vec![if contents.is_empty() {
                    PluginOutput::Message("No hover information".to_string())
                } else {
                    PluginOutput::ShowLspHover {
                        uri,
                        generation: context.generation,
                        contents: contents.to_string(),
                    }
                }]
            }
            LspClientEvent::DefinitionResult {
                context, locations, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                match locations.len() {
                    0 => vec![PluginOutput::Message("Definition not found".to_string())],
                    1 => locations
                        .first()
                        .and_then(|location| {
                            file_uri_to_path(&location.uri).map(|path| {
                                PluginOutput::OpenFileAtLsp {
                                    path,
                                    line: location.line,
                                    character_utf16: location.character_utf16,
                                }
                            })
                        })
                        .into_iter()
                        .collect(),
                    _ => Self::locations_outputs(
                        "LSP: Go to Definition",
                        &locations,
                        "Definition not found",
                    ),
                }
            }
            LspClientEvent::DeclarationResult {
                context, locations, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                Self::locations_outputs(
                    "LSP: Go to Declaration",
                    &locations,
                    "Declaration not found",
                )
            }
            LspClientEvent::TypeDefinitionResult {
                context, locations, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                Self::locations_outputs(
                    "LSP: Go to Type Definition",
                    &locations,
                    "Type definition not found",
                )
            }
            LspClientEvent::ImplementationResult {
                context, locations, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                Self::locations_outputs(
                    "LSP: Go to Implementation",
                    &locations,
                    "Implementation not found",
                )
            }
            LspClientEvent::ReferencesResult {
                context, locations, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let request_key = (uri, context.generation);
                let completed = {
                    let Some(pending) = self.reference_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.locations.extend(locations);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_reference_request(&request_key, ctx)
            }
            LspClientEvent::CompletionResult {
                context,
                completion,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let (Some(uri), Some(line), Some(character_utf16)) =
                    (context.uri, context.line, context.character_utf16)
                else {
                    return Vec::new();
                };
                let completion_context = LspCompletionContext {
                    uri: uri.clone(),
                    generation: context.generation,
                    line,
                    character_utf16,
                };
                if self
                    .dismissed_completion_contexts
                    .get(&uri)
                    .is_some_and(|dismissed| dismissed == &completion_context)
                {
                    return Vec::new();
                }
                if completion.is_incomplete {
                    let session = self
                        .incomplete_completion_sessions
                        .entry(uri.clone())
                        .or_insert_with(|| IncompleteCompletionSession {
                            context: completion_context.clone(),
                            instances: HashSet::new(),
                        });
                    if session.context != completion_context {
                        session.context = completion_context.clone();
                        session.instances.clear();
                    }
                    session.instances.insert(key.clone());
                } else if let Some(session) = self.incomplete_completion_sessions.get_mut(&uri)
                    && session.context == completion_context
                {
                    session.instances.remove(key);
                    if session.instances.is_empty() {
                        self.incomplete_completion_sessions.remove(&uri);
                    }
                }
                let source_server = key.public_id();
                let resolve_available = self
                    .instances
                    .get(key)
                    .and_then(|runtime| runtime.capabilities.as_ref())
                    .is_some_and(|capabilities| capabilities.completion_resolve);
                let Some(binding) = self
                    .doc_bindings
                    .values()
                    .find(|binding| binding.uri == uri)
                    .cloned()
                else {
                    return Vec::new();
                };
                let cache_key = (uri.clone(), context.generation, line, character_utf16);
                let cached = self.completion_cache.entry(cache_key).or_default();
                let mut incoming_seen = Vec::new();
                let mut replaced_candidates = Vec::new();
                let mut next_candidate_id = self.next_completion_candidate_id;
                for mut item in completion.items {
                    let identity = completion_identity(&item);
                    if incoming_seen.contains(&identity) {
                        continue;
                    }
                    incoming_seen.push(identity.clone());
                    item.source_server = Some(source_server.clone());
                    item.resolve_available = resolve_available;
                    item.resolved = !resolve_available;
                    if let Some(existing) = cached
                        .iter_mut()
                        .find(|candidate| completion_identity(candidate) == identity)
                    {
                        if completion_source_is_preferred_or_same(
                            &binding,
                            key,
                            existing.source_server.as_ref(),
                        ) {
                            item.candidate_id = existing.candidate_id;
                            replaced_candidates.push(existing.candidate_id);
                            *existing = item;
                        }
                        continue;
                    }
                    item.candidate_id = next_candidate_id;
                    next_candidate_id = next_candidate_id.wrapping_add(1).max(1);
                    cached.push(item);
                }
                self.next_completion_candidate_id = next_candidate_id;
                for candidate_id in replaced_candidates {
                    self.completion_resolve_pending.remove(&candidate_id);
                    self.completion_accept_after_resolve.remove(&candidate_id);
                }
                cached.sort_by(|left, right| {
                    left.sort_text
                        .as_deref()
                        .unwrap_or(&left.label)
                        .cmp(right.sort_text.as_deref().unwrap_or(&right.label))
                });
                vec![PluginOutput::ShowLspCompletions {
                    context: completion_context,
                    items: cached.clone(),
                }]
            }
            LspClientEvent::CompletionResolveResult {
                context,
                candidate_id,
                item,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let (Some(uri), Some(line), Some(character_utf16)) =
                    (context.uri, context.line, context.character_utf16)
                else {
                    return Vec::new();
                };
                let completion_context = LspCompletionContext {
                    uri,
                    generation: context.generation,
                    line,
                    character_utf16,
                };
                if self.completion_resolve_pending.get(&candidate_id) != Some(&completion_context) {
                    return Vec::new();
                }
                let cache_key = (
                    completion_context.uri.clone(),
                    completion_context.generation,
                    completion_context.line,
                    completion_context.character_utf16,
                );
                let Some(cached) = self.completion_cache.get_mut(&cache_key) else {
                    return Vec::new();
                };
                let Some(existing) = cached
                    .iter_mut()
                    .find(|candidate| candidate.candidate_id == candidate_id)
                else {
                    return Vec::new();
                };
                if existing.source_server.as_ref() != Some(&key.public_id()) {
                    // A higher-priority server replaced this duplicate while
                    // the old source was resolving it. Its late response must
                    // neither overwrite the winner nor consume the winner's
                    // pending resolve state.
                    return Vec::new();
                }
                self.completion_resolve_pending.remove(&candidate_id);
                let accept_after_resolve =
                    self.completion_accept_after_resolve.remove(&candidate_id);
                let mut resolved = *item;
                resolved.candidate_id = candidate_id;
                resolved.source_server = Some(key.public_id());
                resolved.resolve_available = existing.resolve_available;
                resolved.resolved = true;
                *existing = resolved.clone();
                if accept_after_resolve {
                    vec![PluginOutput::ApplyResolvedLspCompletion {
                        context: completion_context,
                        item: Box::new(resolved),
                    }]
                } else {
                    vec![PluginOutput::ShowLspCompletions {
                        context: completion_context,
                        items: cached.clone(),
                    }]
                }
            }
            LspClientEvent::SignatureHelpResult {
                context,
                signature_help,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                signature_help
                    .map(|signature_help| PluginOutput::ShowLspSignatureHelp {
                        uri,
                        generation: context.generation,
                        signature_help,
                    })
                    .into_iter()
                    .collect()
            }
            LspClientEvent::DocumentSymbolsResult {
                context, symbols, ..
            } => {
                if !Self::document_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let request_key = (uri, context.generation, false);
                let completed = {
                    let Some(pending) = self.symbol_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.symbols.extend(symbols);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_symbol_request(&request_key, ctx)
            }
            LspClientEvent::WorkspaceSymbolsResult {
                context, symbols, ..
            } => {
                if !Self::document_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let request_key = (uri, context.generation, true);
                let completed = {
                    let Some(pending) = self.symbol_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.symbols.extend(symbols);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_symbol_request(&request_key, ctx)
            }
            LspClientEvent::InlayHintsResult { context, hints, .. } => {
                if !self.inlay_hints_enabled || !Self::inlay_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let Some(range) = context.range else {
                    return Vec::new();
                };
                let request_key = (uri.clone(), context.generation, range);
                let completed = {
                    let Some(pending) = self.inlay_hint_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.hints.extend(hints);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_inlay_hint_request(&request_key, ctx)
            }
            LspClientEvent::DocumentHighlightsResult {
                context,
                highlights,
                ..
            } => {
                if !self.document_highlights_enabled || !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let (Some(uri), Some(line), Some(character_utf16)) =
                    (context.uri.clone(), context.line, context.character_utf16)
                else {
                    return Vec::new();
                };
                let request_key = (uri, context.generation, line, character_utf16);
                let completed = {
                    let Some(pending) = self.document_highlight_requests.get_mut(&request_key)
                    else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.highlights.extend(highlights);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_document_highlight_request(&request_key, ctx)
            }
            LspClientEvent::DocumentColorsResult {
                context, colors, ..
            } => {
                if !Self::document_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                let request_key = (uri.clone(), context.generation);
                let completed = {
                    let Some(pending) = self.document_color_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.colors.extend(colors);
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_document_color_request(&request_key, ctx)
            }
            LspClientEvent::DocumentLinksResult { context, links, .. } => {
                if !Self::document_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let server = key.public_id();
                let selections = links
                    .into_iter()
                    .map(|link| LspDocumentLinkSelection {
                        server: server.clone(),
                        context: context.clone(),
                        link,
                    })
                    .collect::<Vec<_>>();
                if selections.is_empty() {
                    vec![PluginOutput::Message(
                        "No document links available".to_string(),
                    )]
                } else {
                    vec![PluginOutput::ShowLspDocumentLinks(selections)]
                }
            }
            LspClientEvent::DocumentLinkResolveResult { context, link, .. } => {
                if !Self::document_response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(target) = link.target.as_deref() else {
                    return vec![PluginOutput::Message(
                        "Resolved LSP document link has no target".to_string(),
                    )];
                };
                match Self::safe_document_link_target(target) {
                    Ok(target) => vec![PluginOutput::OpenUrl(target)],
                    Err(message) => vec![PluginOutput::Message(message)],
                }
            }
            LspClientEvent::PrepareRenameResult {
                context,
                valid,
                range,
                placeholder,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                if !valid {
                    return vec![PluginOutput::Message(
                        "The LSP server rejected rename at this position".to_string(),
                    )];
                }
                let fallback = Self::default_rename_placeholder(ctx.editor().active_buffer());
                vec![PluginOutput::PromptLspRename(LspRenamePrompt {
                    server: key.public_id(),
                    context,
                    range,
                    placeholder: placeholder.unwrap_or(fallback),
                })]
            }
            LspClientEvent::RenameResult {
                context, mut edit, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                self.stamp_workspace_edit_versions(key, &mut edit);
                vec![PluginOutput::ApplyLspWorkspaceEdit {
                    edit,
                    label: "LSP rename".to_string(),
                }]
            }
            LspClientEvent::CodeActionsResult {
                context,
                mut actions,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let (Some(uri), Some(range)) = (context.uri.clone(), context.range) else {
                    return Vec::new();
                };
                let request_key = (uri, context.generation, range);
                for action in &mut actions {
                    if let Some(edit) = &mut action.edit {
                        self.stamp_workspace_edit_versions(key, edit);
                    }
                }
                let completed = {
                    let Some(pending) = self.code_action_requests.get_mut(&request_key) else {
                        return Vec::new();
                    };
                    if !pending.pending.remove(key) {
                        return Vec::new();
                    }
                    pending.actions.extend(actions.into_iter().map(|action| {
                        LspCodeActionSelection {
                            server: key.public_id(),
                            context: context.clone(),
                            action,
                        }
                    }));
                    pending.pending.is_empty()
                };
                if !completed {
                    return Vec::new();
                }
                self.finish_code_action_request(&request_key, ctx)
            }
            LspClientEvent::CodeActionResolveResult {
                context,
                mut action,
                ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                if let Some(edit) = &mut action.edit {
                    self.stamp_workspace_edit_versions(key, edit);
                }
                vec![PluginOutput::ApplyLspCodeAction(LspCodeActionSelection {
                    server: key.public_id(),
                    context,
                    action: *action,
                })]
            }
            LspClientEvent::ExecuteCommandResult {
                context, mut edit, ..
            } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                if let Some(edit) = &mut edit {
                    self.stamp_workspace_edit_versions(key, edit);
                    vec![PluginOutput::ApplyLspWorkspaceEdit {
                        edit: edit.clone(),
                        label: "LSP command".to_string(),
                    }]
                } else {
                    vec![PluginOutput::Message("LSP command completed".to_string())]
                }
            }
            LspClientEvent::DocumentFormattingResult { context, edits, .. } => {
                let save_token = context.request_token.filter(|token| {
                    self.pending_format_before_save
                        .get(token)
                        .is_some_and(|pending| pending.server == *key && pending.context == context)
                });
                let collides_with_save = context.request_token.is_none()
                    && self.pending_format_before_save.values().any(|pending| {
                        pending.context.uri == context.uri
                            && pending.context.generation == context.generation
                    });
                if collides_with_save {
                    return Vec::new();
                }
                if !Self::response_is_current(ctx, &context) {
                    if let Some(token) = save_token {
                        self.pending_format_before_save.remove(&token);
                    }
                    return Vec::new();
                }
                let Some(uri) = context.uri.clone() else {
                    return Vec::new();
                };
                let edit = crate::core::lsp_types::LspWorkspaceEdit {
                    document_changes: vec![
                        crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(
                            crate::core::lsp_types::LspTextDocumentEdit {
                                text_document:
                                    crate::core::lsp_types::LspVersionedTextDocumentIdentifier {
                                        uri: uri.clone(),
                                        version: None,
                                        editor_generation: None,
                                    },
                                edits,
                            },
                        ),
                    ],
                };
                if let Some(token) = save_token {
                    self.pending_format_before_save.remove(&token);
                    vec![PluginOutput::FinishLspFormatBeforeSave {
                        context,
                        edit: Some(edit),
                        error: None,
                    }]
                } else {
                    vec![PluginOutput::ApplyLspWorkspaceEdit {
                        edit,
                        label: "LSP formatting".to_string(),
                    }]
                }
            }
            LspClientEvent::RangeFormattingResult { context, edits, .. } => {
                if !Self::response_is_current(ctx, &context) {
                    return Vec::new();
                }
                let Some(uri) = context.uri else {
                    return Vec::new();
                };
                vec![PluginOutput::ApplyLspWorkspaceEdit {
                    edit: crate::core::lsp_types::LspWorkspaceEdit {
                        document_changes: vec![
                            crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(
                                crate::core::lsp_types::LspTextDocumentEdit {
                                    text_document:
                                        crate::core::lsp_types::LspVersionedTextDocumentIdentifier {
                                            uri,
                                            version: None,
                                            editor_generation: None,
                                        },
                                    edits,
                                },
                            ),
                        ],
                    },
                    label: "LSP formatting".to_string(),
                }]
            }
            LspClientEvent::RequestFailed {
                context,
                method,
                message,
                completion_candidate_id,
                locally_unsupported,
                ..
            } => {
                let format_save_token = (method == "textDocument/formatting")
                    .then_some(context.request_token)
                    .flatten()
                    .filter(|token| {
                        self.pending_format_before_save
                            .get(token)
                            .is_some_and(|pending| {
                                pending.server == *key && pending.context == context
                            })
                    });
                let collides_with_save = context.request_token.is_none()
                    && self.pending_format_before_save.values().any(|pending| {
                        pending.context.uri == context.uri
                            && pending.context.generation == context.generation
                    });
                if collides_with_save {
                    return Vec::new();
                }
                if let Some(token) = format_save_token {
                    if locally_unsupported
                        && let Some(next_key) = self
                            .retry_locally_unsupported_single_result(key, &method, &context, ctx)
                    {
                        if let Some(pending) = self.pending_format_before_save.get_mut(&token) {
                            pending.server = next_key;
                        }
                        return Vec::new();
                    }
                    self.pending_format_before_save.remove(&token);
                    return vec![PluginOutput::FinishLspFormatBeforeSave {
                        context,
                        edit: None,
                        error: Some(message),
                    }];
                }
                if locally_unsupported
                    && self
                        .retry_locally_unsupported_single_result(key, &method, &context, ctx)
                        .is_some()
                {
                    return Vec::new();
                }
                if let Some(uri) = context.uri.as_ref() {
                    let document_scoped = matches!(
                        method.as_str(),
                        "textDocument/documentSymbol"
                            | "workspace/symbol"
                            | "textDocument/inlayHint"
                            | "textDocument/documentHighlight"
                            | "textDocument/documentColor"
                            | "textDocument/documentLink"
                            | "documentLink/resolve"
                    );
                    if !(if method == "textDocument/inlayHint" {
                        Self::inlay_response_is_current(ctx, &context)
                    } else if document_scoped {
                        Self::document_response_is_current(ctx, &context)
                    } else {
                        Self::response_is_current(ctx, &context)
                    }) {
                        return Vec::new();
                    }
                    if method == "completionItem/resolve"
                        && let Some(candidate_id) = completion_candidate_id
                    {
                        let Some((line, character_utf16)) =
                            context.line.zip(context.character_utf16)
                        else {
                            return Vec::new();
                        };
                        let completion_context = LspCompletionContext {
                            uri: uri.clone(),
                            generation: context.generation,
                            line,
                            character_utf16,
                        };
                        if self.completion_resolve_pending.get(&candidate_id)
                            != Some(&completion_context)
                        {
                            return Vec::new();
                        }
                        let cache_key = (uri.clone(), context.generation, line, character_utf16);
                        let source_server = key.public_id();
                        let Some(cached) = self.completion_cache.get_mut(&cache_key) else {
                            return Vec::new();
                        };
                        let Some(candidate) = cached
                            .iter_mut()
                            .find(|candidate| candidate.candidate_id == candidate_id)
                        else {
                            return Vec::new();
                        };
                        if candidate.source_server.as_ref() != Some(&source_server) {
                            // A higher-priority source may replace a candidate
                            // while the old source's resolve is in flight. Its
                            // late failure must not consume the winner's state.
                            return Vec::new();
                        }
                        let mut fallback = candidate.clone();
                        // Resolution failed, but the original completion is
                        // still usable. Marking the cached fallback resolved
                        // prevents selection changes from retrying the same
                        // failed resolve indefinitely.
                        fallback.resolved = true;
                        *candidate = fallback.clone();
                        let cached = cached.clone();
                        self.completion_resolve_pending.remove(&candidate_id);
                        let accept_after_resolve =
                            self.completion_accept_after_resolve.remove(&candidate_id);
                        return if accept_after_resolve {
                            vec![PluginOutput::ApplyResolvedLspCompletion {
                                context: completion_context,
                                item: Box::new(fallback),
                            }]
                        } else {
                            vec![PluginOutput::ShowLspCompletions {
                                context: completion_context,
                                items: cached,
                            }]
                        };
                    }
                    if method == "textDocument/completion"
                        && let Some(session) = self.incomplete_completion_sessions.get_mut(uri)
                        && context.line.zip(context.character_utf16).is_some_and(
                            |(line, character_utf16)| {
                                session.context
                                    == LspCompletionContext {
                                        uri: uri.clone(),
                                        generation: context.generation,
                                        line,
                                        character_utf16,
                                    }
                            },
                        )
                    {
                        session.instances.remove(key);
                        if session.instances.is_empty() {
                            self.incomplete_completion_sessions.remove(uri);
                        }
                    }
                    if method == "textDocument/prepareRename" {
                        return vec![PluginOutput::PromptLspRename(LspRenamePrompt {
                            server: key.public_id(),
                            context,
                            range: None,
                            placeholder: Self::default_rename_placeholder(
                                ctx.editor().active_buffer(),
                            ),
                        })];
                    }
                    if method == "textDocument/references" {
                        let request_key = (uri.clone(), context.generation);
                        if let Some(pending) = self.reference_requests.get_mut(&request_key) {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_reference_request(&request_key, ctx);
                            }
                        }
                    }
                    if method == "textDocument/codeAction"
                        && let Some(range) = context.range
                    {
                        let request_key = (uri.clone(), context.generation, range);
                        if let Some(pending) = self.code_action_requests.get_mut(&request_key) {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_code_action_request(&request_key, ctx);
                            }
                        }
                    }
                    if matches!(
                        method.as_str(),
                        "textDocument/documentSymbol" | "workspace/symbol"
                    ) {
                        let is_workspace = method == "workspace/symbol";
                        let request_key = (uri.clone(), context.generation, is_workspace);
                        if let Some(pending) = self.symbol_requests.get_mut(&request_key) {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_symbol_request(&request_key, ctx);
                            }
                        }
                    }
                    if method == "textDocument/inlayHint" {
                        let Some(range) = context.range else {
                            return Vec::new();
                        };
                        let request_key = (uri.clone(), context.generation, range);
                        if let Some(pending) = self.inlay_hint_requests.get_mut(&request_key) {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_inlay_hint_request(&request_key, ctx);
                            }
                        }
                    }
                    if method == "textDocument/documentHighlight" {
                        let (Some(line), Some(character_utf16)) =
                            (context.line, context.character_utf16)
                        else {
                            return Vec::new();
                        };
                        let request_key = (uri.clone(), context.generation, line, character_utf16);
                        if let Some(pending) =
                            self.document_highlight_requests.get_mut(&request_key)
                        {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_document_highlight_request(&request_key, ctx);
                            }
                        }
                    }
                    if method == "textDocument/documentColor" {
                        let request_key = (uri.clone(), context.generation);
                        if let Some(pending) = self.document_color_requests.get_mut(&request_key) {
                            let removed = pending.pending.remove(key);
                            if removed && pending.pending.is_empty() {
                                return self.finish_document_color_request(&request_key, ctx);
                            }
                        }
                    }
                }
                vec![PluginOutput::Message(format!(
                    "LSP request failed ({server_id}, {method}): {message}"
                ))]
            }
            LspClientEvent::LogMessage { message, .. } => {
                debug_log!(ctx.config(), "lsp: server={} log={}", server_id, message);
                Vec::new()
            }
            LspClientEvent::ShowMessage { message, .. } => {
                vec![PluginOutput::Message(format!(
                    "LSP ({server_id}): {message}"
                ))]
            }
            LspClientEvent::Progress { token, value } => {
                debug_log!(
                    ctx.config(),
                    "lsp: server={} progress={:?} value={}",
                    server_id,
                    token,
                    value
                );
                Vec::new()
            }
            LspClientEvent::Error(message) => {
                if let Some(runtime) = self.instances.get_mut(key) {
                    runtime.state = RuntimeState::Stopped;
                    runtime.capabilities = None;
                    runtime.retry_after = Some(Instant::now() + FAILED_SERVER_RETRY_DELAY);
                }
                debug_log!(
                    ctx.config(),
                    "lsp: server={} root={} error={}",
                    server_id,
                    key.root.display(),
                    message
                );
                let mut output = self.clear_instance_diagnostics(key);
                output.extend(self.clear_instance_inlay_hints(key));
                output.extend(self.clear_instance_document_highlights(key));
                output.extend(self.fail_format_saves_for_instance(
                    key,
                    &format!("LSP error ({server_id}): {message}"),
                ));
                output.extend(self.clear_instance_document_colors(key));
                output.extend(self.release_pending_aggregates_for_instance(key, ctx));
                if self.clear_instance_completion_state(key) {
                    output.push(PluginOutput::CloseLspCompletion);
                }
                output.push(PluginOutput::Message(format!(
                    "LSP error ({server_id}): {message}"
                )));
                output
            }
        }
    }
}

impl Plugin for LspPlugin {
    fn id(&self) -> &str {
        "lsp"
    }

    fn commands(&self) -> &[PluginCommandSpec] {
        &self.commands
    }

    fn on_command(&mut self, command_id: &str, ctx: &PluginContext) -> Vec<PluginOutput> {
        let document = ctx.editor().active_buffer();
        let doc_id = document.id;
        if matches!(
            command_id,
            "lsp.diagnostic_next"
                | "lsp.diagnostic_previous"
                | "lsp.diagnostics_document"
                | "lsp.diagnostics_workspace"
        ) {
            let active_uri = document.file_path.as_deref().and_then(path_to_file_uri);
            return self.diagnostic_outputs(
                command_id,
                active_uri.as_deref(),
                document.cursor_position_utf16(),
            );
        }
        if command_id == "lsp.goto_definition"
            && let Some(outputs) = self.builtin_markdown_definition(document, ctx.project_root())
        {
            return outputs;
        }

        if command_id == "lsp.format" {
            let active_uri = document.file_path.as_deref().and_then(path_to_file_uri);
            if self.pending_format_before_save.values().any(|pending| {
                pending.context.uri == active_uri && pending.context.generation == document.version
            }) {
                return vec![PluginOutput::Message(
                    "Format-on-save is already pending".to_string(),
                )];
            }
        }

        self.rebind_document(doc_id, ctx);
        if command_id == "lsp.rename" {
            return self.request_rename(doc_id, ctx);
        }
        if command_id == "lsp.code_actions" {
            return self.request_code_actions(doc_id, ctx);
        }
        if command_id == "lsp.health" {
            return vec![PluginOutput::Message(self.health_message(doc_id, ctx))];
        }
        if command_id == "lsp.toggle_document_highlights" {
            self.document_highlights_enabled = !self.document_highlights_enabled;
            self.pending_document_highlight.clear();
            self.last_document_highlight_cursor = None;
            self.document_highlight_requests.clear();
            let mut uris = HashSet::new();
            let mut output = self
                .doc_bindings
                .values()
                .filter(|binding| uris.insert(binding.uri.clone()))
                .map(|binding| PluginOutput::ClearLspDocumentHighlights {
                    uri: binding.uri.clone(),
                })
                .collect::<Vec<_>>();
            if self.document_highlights_enabled {
                let sent = self.request_feature(doc_id, LspFeature::DocumentHighlights, ctx, None);
                output.push(PluginOutput::Message(if sent > 0 {
                    "LSP document highlights enabled".to_string()
                } else {
                    "Document highlights enabled, but no capable LSP server is available"
                        .to_string()
                }));
            } else {
                output.push(PluginOutput::Message(
                    "LSP document highlights disabled".to_string(),
                ));
            }
            return output;
        }
        if command_id == "lsp.toggle_inlay_hints" {
            let Some(uri) = self
                .doc_bindings
                .get(&doc_id)
                .map(|binding| binding.uri.clone())
            else {
                return vec![PluginOutput::Message(
                    "Inlay hints require a file-backed LSP document".to_string(),
                )];
            };
            self.inlay_hints_enabled = !self.inlay_hints_enabled;
            if !self.inlay_hints_enabled {
                self.pending_inlay_hint.clear();
                self.last_inlay_view.clear();
                self.inlay_hint_requests.clear();
                let mut uris = HashSet::new();
                let mut output = self
                    .doc_bindings
                    .values()
                    .filter(|binding| uris.insert(binding.uri.clone()))
                    .map(|binding| PluginOutput::ClearLspInlayHints {
                        uri: binding.uri.clone(),
                    })
                    .collect::<Vec<_>>();
                output.push(PluginOutput::Message(
                    "LSP inlay hints disabled".to_string(),
                ));
                return output;
            }
            if let Some(document) = ctx.document(doc_id) {
                self.last_inlay_view
                    .insert(doc_id, (document.version, document.scroll_offset));
            }
            let sent = self.request_feature(doc_id, LspFeature::InlayHints, ctx, None);
            let mut output = vec![PluginOutput::ClearLspInlayHints { uri }];
            output.push(PluginOutput::Message(if sent > 0 {
                "LSP inlay hints enabled".to_string()
            } else {
                "Inlay hints enabled, but no capable LSP server is available".to_string()
            }));
            return output;
        }
        if command_id == "lsp.restart" {
            let Some(binding) = self.doc_bindings.get(&doc_id).cloned() else {
                return vec![PluginOutput::Message(
                    "LSP is not configured for this file".to_string(),
                )];
            };
            let mut restarted = 0;
            let mut output = Vec::new();
            for key in &binding.instances {
                if self.restart_instance(key) {
                    restarted += 1;
                    output.extend(self.release_pending_aggregates_for_instance(key, ctx));
                }
            }
            if restarted == 0 {
                return vec![PluginOutput::Message(
                    "LSP restart failed; run LSP: Health".to_string(),
                )];
            }
            self.dirty_docs.insert(doc_id);
            output.push(PluginOutput::Message(format!(
                "Restarting {restarted} LSP server(s)"
            )));
            return output;
        }

        let feature = match command_id {
            "lsp.hover" => LspFeature::Hover,
            "lsp.goto_definition" => LspFeature::Definition,
            "lsp.goto_declaration" => LspFeature::Declaration,
            "lsp.goto_type_definition" => LspFeature::TypeDefinition,
            "lsp.goto_implementation" => LspFeature::Implementation,
            "lsp.find_references" => LspFeature::References,
            "lsp.completion" => LspFeature::Completion,
            "lsp.signature_help" => LspFeature::SignatureHelp,
            "lsp.format" => LspFeature::DocumentFormatting,
            "lsp.format_selection" => LspFeature::RangeFormatting,
            "lsp.document_symbols" => LspFeature::DocumentSymbols,
            "lsp.workspace_symbols" => LspFeature::WorkspaceSymbols,
            "lsp.document_highlights" => LspFeature::DocumentHighlights,
            "lsp.document_colors" => LspFeature::DocumentColors,
            "lsp.document_links" => LspFeature::DocumentLinks,
            _ => return Vec::new(),
        };
        let completion_request =
            (feature == LspFeature::Completion).then(|| CompletionRequestOptions {
                trigger_kind: 1,
                trigger_character: None,
                incomplete_instances: None,
            });
        let sent = self.request_feature(doc_id, feature, ctx, completion_request);
        if sent > 0 {
            return Vec::new();
        }
        if feature == LspFeature::Definition {
            vec![PluginOutput::LspGotoDefinitionUnavailable]
        } else {
            vec![PluginOutput::Message(
                "No capable LSP server; run LSP: Health".to_string(),
            )]
        }
    }

    fn on_event(&mut self, event: &PluginEvent, ctx: &PluginContext) -> Vec<PluginOutput> {
        match event {
            PluginEvent::BufferActivated { doc_id } => {
                self.rebind_document(*doc_id, ctx);
                if self.start_mode == LspStartMode::OnDemand {
                    let keys = self
                        .doc_bindings
                        .get(doc_id)
                        .map(|binding| binding.instances.clone())
                        .unwrap_or_default();
                    for key in keys {
                        let _ = self.ensure_instance_started(&key);
                    }
                }
                self.dirty_docs.insert(*doc_id);
                self.pending_document_highlight.clear();
                self.pending_document_color.clear();
                self.document_highlight_requests.clear();
                self.document_color_requests.clear();
                self.last_document_highlight_cursor = None;
                if let Some(document) = ctx.document(*doc_id) {
                    self.pending_pull_diagnostics.insert(
                        *doc_id,
                        ScheduledRequest {
                            generation: document.version,
                            due: Instant::now(),
                            completion: None,
                        },
                    );
                }
                let mut output = vec![PluginOutput::CloseLspCompletion];
                if let Some(uri) = self
                    .doc_bindings
                    .get(doc_id)
                    .map(|binding| binding.uri.clone())
                {
                    output.push(PluginOutput::ClearLspDocumentHighlights { uri: uri.clone() });
                    output.push(PluginOutput::ClearLspDocumentColors { uri });
                }
                if let Some(document) = ctx.document(*doc_id) {
                    self.pending_document_color.insert(
                        *doc_id,
                        ScheduledRequest {
                            generation: document.version,
                            due: Instant::now(),
                            completion: None,
                        },
                    );
                }
                if self.inlay_hints_enabled {
                    if let Some(document) = ctx.document(*doc_id) {
                        self.last_inlay_view
                            .insert(*doc_id, (document.version, document.scroll_offset));
                    }
                    if let Some(uri) = self
                        .doc_bindings
                        .get(doc_id)
                        .map(|binding| binding.uri.clone())
                    {
                        output.push(PluginOutput::ClearLspInlayHints { uri });
                    }
                    let _ = self.request_feature(*doc_id, LspFeature::InlayHints, ctx, None);
                }
                output
            }
            PluginEvent::BufferChanged { doc_id } => {
                self.rebind_document(*doc_id, ctx);
                self.dirty_docs.insert(*doc_id);
                if let Some(binding) = self.doc_bindings.get(doc_id) {
                    let uri = binding.uri.clone();
                    let current_generation = ctx.document(*doc_id).map_or(0, |d| d.version);
                    self.completion_cache
                        .retain(|(cached_uri, generation, _, _), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    let stale_candidates: HashSet<_> = self
                        .completion_resolve_pending
                        .iter()
                        .filter(|(_, context)| {
                            context.uri == uri && context.generation != current_generation
                        })
                        .map(|(candidate_id, _)| *candidate_id)
                        .collect();
                    self.completion_resolve_pending
                        .retain(|candidate_id, _| !stale_candidates.contains(candidate_id));
                    self.completion_accept_after_resolve
                        .retain(|candidate_id| !stale_candidates.contains(candidate_id));
                    self.reference_requests
                        .retain(|(cached_uri, generation), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    self.symbol_requests
                        .retain(|(cached_uri, generation, _), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    self.inlay_hint_requests
                        .retain(|(cached_uri, generation, _), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    self.document_highlight_requests
                        .retain(|(cached_uri, generation, _, _), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    self.document_color_requests
                        .retain(|(cached_uri, generation), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                    self.code_action_requests
                        .retain(|(cached_uri, generation, _), _| {
                            cached_uri != &uri || *generation == current_generation
                        });
                }
                if let Some(document) = ctx.document(*doc_id) {
                    self.pending_pull_diagnostics.insert(
                        *doc_id,
                        ScheduledRequest {
                            generation: document.version,
                            due: Instant::now() + AUTO_PULL_DIAGNOSTICS_DEBOUNCE,
                            completion: None,
                        },
                    );
                }
                self.schedule_automatic_requests(*doc_id, ctx)
            }
            PluginEvent::BufferPathChanged { doc_id, old_path } => {
                let old_uri = self
                    .doc_bindings
                    .get(doc_id)
                    .map(|binding| binding.uri.clone())
                    .or_else(|| old_path.as_deref().and_then(path_to_file_uri));
                if let Some(old_uri) = old_uri.as_ref()
                    && let Some(binding) = self.doc_bindings.get(doc_id)
                {
                    for key in &binding.instances {
                        if let Some(handle) = self
                            .instances
                            .get(key)
                            .and_then(|runtime| runtime.handle.as_ref())
                        {
                            let _ = handle.command_tx.send(LspClientCommand::DidClose {
                                uri: old_uri.to_string(),
                            });
                        }
                    }
                }
                self.doc_bindings.remove(doc_id);
                if let Some(old_uri) = old_uri.as_ref() {
                    self.diagnostics_by_instance
                        .retain(|(_, uri), _| uri != old_uri);
                    self.pull_diagnostics_by_instance
                        .retain(|(_, uri), _| uri != old_uri);
                    self.completion_cache
                        .retain(|(uri, _, _, _), _| uri != old_uri);
                    self.incomplete_completion_sessions.remove(old_uri);
                    let stale_candidates: HashSet<_> = self
                        .completion_resolve_pending
                        .iter()
                        .filter(|(_, context)| &context.uri == old_uri)
                        .map(|(candidate_id, _)| *candidate_id)
                        .collect();
                    self.completion_resolve_pending
                        .retain(|candidate_id, _| !stale_candidates.contains(candidate_id));
                    self.completion_accept_after_resolve
                        .retain(|candidate_id| !stale_candidates.contains(candidate_id));
                    self.reference_requests.retain(|(uri, _), _| uri != old_uri);
                    self.symbol_requests.retain(|(uri, _, _), _| uri != old_uri);
                    self.inlay_hint_requests
                        .retain(|(uri, _, _), _| uri != old_uri);
                    self.document_highlight_requests
                        .retain(|(uri, _, _, _), _| uri != old_uri);
                    self.document_color_requests
                        .retain(|(uri, _), _| uri != old_uri);
                    self.code_action_requests
                        .retain(|(uri, _, _), _| uri != old_uri);
                    self.wire_generations.retain(|(_, uri), _| uri != old_uri);
                }
                self.rebind_document(*doc_id, ctx);
                self.dirty_docs.insert(*doc_id);
                let mut output = vec![PluginOutput::CloseLspCompletion];
                if let Some(uri) = old_uri {
                    output.push(PluginOutput::ClearLspInlayHints { uri: uri.clone() });
                    output.push(PluginOutput::ClearLspDocumentHighlights { uri: uri.clone() });
                    output.push(PluginOutput::ClearLspDocumentColors { uri });
                }
                if let Some(path) = old_path {
                    output.push(PluginOutput::ClearDiagnostics { path: path.clone() });
                }
                output
            }
            PluginEvent::LspFormatBeforeSaveRequested { doc_id, context } => {
                if !Self::document_response_is_current(ctx, context)
                    || ctx.document(*doc_id).map(|document| document.id) != Some(*doc_id)
                {
                    return vec![PluginOutput::FinishLspFormatBeforeSave {
                        context: context.clone(),
                        edit: None,
                        error: Some("format-on-save context is stale".to_string()),
                    }];
                }
                if let (Some(token), Some(key)) = (
                    context.request_token,
                    self.request_format_before_save(*doc_id, context, ctx),
                ) {
                    self.pending_format_before_save.insert(
                        token,
                        PendingFormatBeforeSave {
                            server: key,
                            context: context.clone(),
                        },
                    );
                    Vec::new()
                } else {
                    vec![PluginOutput::FinishLspFormatBeforeSave {
                        context: context.clone(),
                        edit: None,
                        error: Some("no capable LSP formatter is available".to_string()),
                    }]
                }
            }
            PluginEvent::BufferSaved { doc_id } => {
                self.rebind_document(*doc_id, ctx);
                let _ = self.sync_document(*doc_id, ctx);
                self.dirty_docs.remove(doc_id);
                let Some(document) = ctx.document(*doc_id) else {
                    return Vec::new();
                };
                let Some(binding) = self.doc_bindings.get(doc_id).cloned() else {
                    return Vec::new();
                };
                for key in binding.instances {
                    if let Some(handle) = self
                        .instances
                        .get(&key)
                        .and_then(|runtime| runtime.handle.as_ref())
                    {
                        let _ = handle.command_tx.send(LspClientCommand::DidSave {
                            uri: binding.uri.clone(),
                            text: document.rope.to_string(),
                        });
                    }
                }
                let _ = self.request_feature(*doc_id, LspFeature::PullDiagnostics, ctx, None);
                Vec::new()
            }
            PluginEvent::BufferClosed { doc_id, path } => {
                let uri = self
                    .doc_bindings
                    .get(doc_id)
                    .map(|binding| binding.uri.clone())
                    .or_else(|| path.as_deref().and_then(path_to_file_uri));
                self.close_document(*doc_id);
                let mut output = vec![PluginOutput::CloseLspCompletion];
                if let Some(uri) = uri {
                    output.push(PluginOutput::ClearLspDocumentHighlights { uri: uri.clone() });
                    output.push(PluginOutput::ClearLspDocumentColors { uri });
                }
                if let Some(path) = path {
                    output.push(PluginOutput::ClearDiagnostics { path: path.clone() });
                }
                output
            }
            PluginEvent::LspRenameSubmitted { prompt, new_name } => {
                if !Self::response_is_current(ctx, &prompt.context) {
                    return vec![PluginOutput::Message(
                        "Discarded stale LSP rename".to_string(),
                    )];
                }
                let (Some(uri), Some(line), Some(character_utf16)) = (
                    prompt.context.uri.clone(),
                    prompt.context.line,
                    prompt.context.character_utf16,
                ) else {
                    return Vec::new();
                };
                let key = ServerInstanceKey::from_public(&prompt.server);
                let sent = self
                    .instances
                    .get(&key)
                    .and_then(|runtime| runtime.handle.as_ref())
                    .is_some_and(|handle| {
                        handle
                            .command_tx
                            .send(LspClientCommand::RequestRename {
                                uri,
                                line,
                                character_utf16,
                                generation: prompt.context.generation,
                                new_name: new_name.clone(),
                            })
                            .is_ok()
                    });
                if sent {
                    Vec::new()
                } else {
                    vec![PluginOutput::Message(
                        "Failed to request LSP rename".to_string(),
                    )]
                }
            }
            PluginEvent::LspCodeActionSelected(selection) => {
                self.select_code_action(selection, ctx)
            }
            PluginEvent::LspDocumentLinkSelected(selection) => {
                self.select_document_link(selection, ctx)
            }
            PluginEvent::LspCompletionResolveRequested {
                context,
                item,
                accept_after_resolve,
            } => self.request_completion_resolve(context, item, *accept_after_resolve, ctx),
            PluginEvent::LspCompletionClosed { context } => {
                self.dismiss_completion_session(context);
                Vec::new()
            }
            PluginEvent::LspExecuteCommand {
                server,
                context,
                command,
                origin,
            } => self.execute_lsp_command(server, context, command, *origin, ctx),
            PluginEvent::Tick => Vec::new(),
        }
    }

    fn poll(&mut self, ctx: &PluginContext) -> Vec<PluginOutput> {
        let mut output = Vec::new();
        if self.clear_invalid_completion_sessions(ctx) {
            output.push(PluginOutput::CloseLspCompletion);
        }
        let recoverable: Vec<ServerInstanceKey> = self
            .instance_order
            .iter()
            .filter(|key| {
                self.instances.get(*key).is_some_and(|runtime| {
                    runtime.state == RuntimeState::Stopped
                        && runtime
                            .retry_after
                            .is_some_and(|retry| retry <= Instant::now())
                }) && self
                    .doc_bindings
                    .values()
                    .any(|binding| binding.instances.contains(*key))
            })
            .cloned()
            .collect();
        for key in recoverable {
            if self.ensure_instance_started(&key) {
                self.reopen_documents_for_instance(&key);
            }
        }

        let dirty: Vec<DocumentId> = self.dirty_docs.iter().copied().collect();
        for doc_id in dirty {
            if self.sync_document(doc_id, ctx) {
                self.dirty_docs.remove(&doc_id);
            }
        }
        if self.inlay_hints_enabled {
            let document = ctx.editor().active_buffer();
            let view = (document.version, document.scroll_offset);
            if self.last_inlay_view.get(&document.id) != Some(&view)
                && self.doc_bindings.contains_key(&document.id)
            {
                self.last_inlay_view.insert(document.id, view);
                self.pending_inlay_hint.insert(
                    document.id,
                    ScheduledRequest {
                        generation: document.version,
                        due: Instant::now() + AUTO_INLAY_HINT_DEBOUNCE,
                        completion: None,
                    },
                );
            }
        }
        if self.document_highlights_enabled {
            let document = ctx.editor().active_buffer();
            let (line, character_utf16) = document.cursor_position_utf16();
            let cursor = (document.id, document.version, line, character_utf16);
            if self.last_document_highlight_cursor != Some(cursor)
                && self.doc_bindings.contains_key(&document.id)
            {
                self.last_document_highlight_cursor = Some(cursor);
                self.pending_document_highlight.insert(
                    document.id,
                    ScheduledRequest {
                        generation: document.version,
                        due: Instant::now() + AUTO_DOCUMENT_HIGHLIGHT_DEBOUNCE,
                        completion: None,
                    },
                );
                if let Some(uri) = self
                    .doc_bindings
                    .get(&document.id)
                    .map(|binding| binding.uri.clone())
                {
                    output.push(PluginOutput::ClearLspDocumentHighlights { uri });
                }
            }
        }
        self.dispatch_due_requests(ctx);

        let keys = self.instance_order.clone();
        for key in keys {
            loop {
                let event = self
                    .instances
                    .get(&key)
                    .and_then(|runtime| runtime.handle.as_ref())
                    .and_then(|handle| handle.event_rx.try_recv().ok());
                let Some(event) = event else {
                    break;
                };
                output.extend(self.handle_instance_event(&key, event, ctx));
            }
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::editor::Editor;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn config_without_lsp_servers() -> Config {
        let mut config = Config::default();
        config.lsp.servers.clear();
        config
    }

    fn executable_server(root: &Path, id: &str, languages: &[&str]) -> LspServerConfig {
        let command = root.join(id);
        fs::write(&command, "#!/bin/sh\nexit 0\n").expect("write executable");
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&command).expect("metadata").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&command, permissions).expect("chmod");
        }
        LspServerConfig {
            id: id.to_string(),
            command: command.to_string_lossy().to_string(),
            languages: languages
                .iter()
                .map(|language| (*language).to_string())
                .collect(),
            ..LspServerConfig::default()
        }
    }

    fn char_idx(text: &str, needle: &str) -> usize {
        let byte = text.find(needle).expect("needle");
        text[..byte].chars().count()
    }

    fn test_diagnostic(line: usize, character: usize, message: &str) -> LspDiagnostic {
        LspDiagnostic {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line,
                    character_utf16: character,
                },
                end: crate::core::lsp_types::LspPosition {
                    line,
                    character_utf16: character + 1,
                },
            },
            message: message.to_string(),
            severity: crate::core::lsp_types::LspSeverity::Warning,
            code: None,
            code_description_href: None,
            source: Some("test".to_string()),
            tags: Vec::new(),
            related_information: Vec::new(),
            data: None,
            server_id: None,
        }
    }

    #[test]
    fn jsx_routes_by_internal_id_and_keeps_react_wire_id() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("component.jsx");
        fs::write(&path, "export const C = () => <div />;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "ts-ls", &["jsx"])];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let binding = plugin
            .doc_bindings
            .get(&editor.active_buffer().id)
            .expect("binding");
        assert_eq!(binding.internal_language_id, "jsx");
        assert_eq!(binding.wire_language_id, "javascriptreact");
        assert_eq!(binding.instances.len(), 1);
    }

    #[test]
    fn configured_server_order_is_preserved_for_a_document() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const x = 1;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["typescript"]),
            executable_server(temp.path(), "second-ls", &["typescript"]),
        ];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let binding = plugin
            .doc_bindings
            .get(&editor.active_buffer().id)
            .expect("binding");
        let ids: Vec<&str> = binding
            .instances
            .iter()
            .map(|key| plugin.server_configs[key.definition_index].id.as_str())
            .collect();
        assert_eq!(ids, ["first-ls", "second-ls"]);
    }

    #[test]
    fn language_override_controls_wire_id_roots_and_server_order() {
        let temp = tempdir().unwrap();
        let package = temp.path().join("package");
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(package.join("workspace.json"), "{}").unwrap();
        let path = package.join("src/component.tsx");
        fs::write(&path, "export const C = () => <div />;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["tsx"]),
            executable_server(temp.path(), "second-ls", &["tsx"]),
        ];
        config.lsp.languages = vec![crate::config::LspLanguageConfig {
            id: "tsx".to_string(),
            language_id: Some("custom-react".to_string()),
            roots: Some(vec!["workspace.json".to_string()]),
            language_servers: Some(vec!["second-ls".into(), "first-ls".into()]),
        }];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let binding = &plugin.doc_bindings[&editor.active_buffer().id];
        assert_eq!(binding.wire_language_id, "custom-react");
        assert_eq!(
            binding.instances[0].root,
            fs::canonicalize(package).unwrap()
        );
        let ids: Vec<&str> = binding
            .instances
            .iter()
            .map(|key| plugin.server_configs[key.definition_index].id.as_str())
            .collect();
        assert_eq!(ids, ["second-ls", "first-ls"]);
    }

    #[test]
    fn helix_feature_names_and_filter_precedence_are_deterministic() {
        let feature_names = [
            "format",
            "goto-declaration",
            "goto-definition",
            "goto-type-definition",
            "goto-reference",
            "goto-implementation",
            "signature-help",
            "hover",
            "document-highlight",
            "completion",
            "code-action",
            "document-links",
            "workspace-command",
            "document-symbols",
            "workspace-symbols",
            "diagnostics",
            "pull-diagnostics",
            "rename-symbol",
            "inlay-hints",
            "document-colors",
            "call-hierarchy",
        ];
        for name in feature_names {
            let feature = HelixLspFeature::from_name(name).expect("official Helix feature name");
            assert_eq!(feature.name(), name);
        }
        assert_eq!(HelixLspFeature::from_name("Completion"), None);

        let server = LspLanguageServerRef::Features(crate::config::LspLanguageServerFeatures {
            name: "test-ls".to_string(),
            only_features: Some(vec![
                "format".to_string(),
                "hover".to_string(),
                "unknown-feature".to_string(),
                "unknown-feature".to_string(),
            ]),
            except_features: Some(vec!["hover".to_string(), "also-unknown".to_string()]),
        });
        let policy = ServerFeaturePolicy::from_server_ref(&server);
        assert!(policy.allows(LspFeature::DocumentFormatting));
        assert!(policy.allows(LspFeature::RangeFormatting));
        assert!(!policy.allows(LspFeature::Hover));
        assert!(!policy.allows(LspFeature::Completion));
        assert_eq!(policy.unknown, ["unknown-feature", "also-unknown"]);

        let empty_only = LspLanguageServerRef::Features(crate::config::LspLanguageServerFeatures {
            name: "test-ls".to_string(),
            only_features: Some(Vec::new()),
            except_features: None,
        });
        assert!(
            ServerFeaturePolicy::from_server_ref(&empty_only).allows(LspFeature::Completion),
            "Helix treats an empty only-features list like an omitted list"
        );

        let unknown_only =
            LspLanguageServerRef::Features(crate::config::LspLanguageServerFeatures {
                name: "test-ls".to_string(),
                only_features: Some(vec!["unknown-feature".to_string()]),
                except_features: None,
            });
        assert!(
            !ServerFeaturePolicy::from_server_ref(&unknown_only).allows(LspFeature::Completion),
            "an unknown-only allow-list must not accidentally enable features"
        );
    }

    #[test]
    fn language_server_filters_route_features_and_deduplicate_first_match() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = 1;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let doc_id = editor.active_buffer().id;
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["typescript"]),
            executable_server(temp.path(), "second-ls", &["typescript"]),
            executable_server(temp.path(), "FIRST-LS", &["typescript"]),
        ];
        config.lsp.languages = vec![crate::config::LspLanguageConfig {
            id: "typescript".to_string(),
            language_servers: Some(vec![
                LspLanguageServerRef::Features(crate::config::LspLanguageServerFeatures {
                    name: "first-ls".to_string(),
                    only_features: Some(vec![
                        "completion".to_string(),
                        "diagnostics".to_string(),
                        "workspace-command".to_string(),
                        "typo".to_string(),
                    ]),
                    except_features: None,
                }),
                "FIRST-LS".into(),
                "missing-ls".into(),
                LspLanguageServerRef::Features(crate::config::LspLanguageServerFeatures {
                    name: "second-ls".to_string(),
                    only_features: None,
                    except_features: Some(vec![
                        "completion".to_string(),
                        "diagnostics".to_string(),
                        "workspace-command".to_string(),
                    ]),
                }),
                "SECOND-LS".into(),
            ]),
            ..crate::config::LspLanguageConfig::default()
        }];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings.get(&doc_id).expect("binding");
        let ids = binding
            .instances
            .iter()
            .map(|key| plugin.server_configs[key.definition_index].id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first-ls", "second-ls"]);
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::Completion)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["first-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::Hover)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["second-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::Diagnostics)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["first-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::WorkspaceCommand)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["first-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::DocumentHighlights)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["second-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::DocumentColors)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["second-ls"]
        );
        assert_eq!(
            plugin
                .feature_instances(doc_id, LspFeature::DocumentLinks)
                .iter()
                .map(|key| plugin.server_configs[key.definition_index].id.as_str())
                .collect::<Vec<_>>(),
            ["second-ls"]
        );
        assert_eq!(
            binding.feature_policies[&binding.instances[0]].unknown,
            ["typo"]
        );

        let uri = binding.uri.clone();
        let first = binding.instances[0].clone();
        let second = binding.instances[1].clone();
        let denied = plugin.handle_instance_event(
            &second,
            LspClientEvent::PublishDiagnostics {
                uri: uri.clone(),
                version: None,
                diagnostics: vec![test_diagnostic(0, 0, "denied")],
            },
            &ctx,
        );
        assert!(denied.is_empty());
        assert!(plugin.diagnostics_by_instance.is_empty());

        let command_context =
            LspRequestContext::document_position(uri.clone(), editor.active_buffer().version, 0, 0);
        let denied_command = plugin.execute_lsp_command(
            &second.public_id(),
            &command_context,
            &crate::core::lsp_types::LspCommand {
                title: "Denied".to_string(),
                command: "example.denied".to_string(),
                arguments: Vec::new(),
            },
            LspCommandOrigin::Workspace,
            &ctx,
        );
        assert!(matches!(
            denied_command.as_slice(),
            [PluginOutput::Message(message)] if message.contains("feature filters")
        ));

        let allowed = plugin.handle_instance_event(
            &first,
            LspClientEvent::PublishDiagnostics {
                uri,
                version: None,
                diagnostics: vec![test_diagnostic(0, 0, "allowed")],
            },
            &ctx,
        );
        assert!(matches!(
            allowed.as_slice(),
            [PluginOutput::SetDiagnostics { diagnostics, .. }]
                if diagnostics.len() == 1
                    && diagnostics[0].server_id.as_deref() == Some("first-ls")
        ));
    }

    #[test]
    fn queued_single_result_retries_next_capable_server_only_for_local_unsupported() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["typescript"]),
            executable_server(temp.path(), "second-ls", &["typescript"]),
        ];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings[&doc_id].clone();
        let first = binding.instances[0].clone();
        let second = binding.instances[1].clone();
        let (second_handle, second_commands) = LspClientHandle::test_channel();
        plugin.instances.insert(
            first.clone(),
            LspServerRuntime {
                handle: None,
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary::default()),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        plugin.instances.insert(
            second,
            LspServerRuntime {
                handle: Some(second_handle),
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    hover: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        let context =
            LspRequestContext::document_position(binding.uri, editor.active_buffer().version, 0, 0);
        let output = plugin.handle_instance_event(
            &first,
            LspClientEvent::RequestFailed {
                request_id: 1,
                context: context.clone(),
                method: "textDocument/hover".to_string(),
                message: "LSP server does not advertise support for textDocument/hover".to_string(),
                completion_candidate_id: None,
                locally_unsupported: true,
            },
            &ctx,
        );
        assert!(output.is_empty());
        assert!(matches!(
            second_commands.try_recv(),
            Ok(LspClientCommand::RequestHover { generation, .. })
                if generation == context.generation
        ));

        let output = plugin.handle_instance_event(
            &first,
            LspClientEvent::RequestFailed {
                request_id: 2,
                context,
                method: "textDocument/hover".to_string(),
                message: "server rejected this hover".to_string(),
                completion_candidate_id: None,
                locally_unsupported: false,
            },
            &ctx,
        );
        assert!(
            matches!(output.as_slice(), [PluginOutput::Message(message)] if message.contains("server rejected"))
        );
        assert!(second_commands.try_recv().is_err());
    }

    #[test]
    fn code_action_commands_inherit_code_action_feature_policy() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "actions", &["typescript"])];
        config.lsp.languages = vec![crate::config::LspLanguageConfig {
            id: "typescript".to_string(),
            language_servers: Some(vec![LspLanguageServerRef::Features(
                crate::config::LspLanguageServerFeatures {
                    name: "actions".to_string(),
                    only_features: Some(vec!["code-action".to_string()]),
                    except_features: None,
                },
            )]),
            ..crate::config::LspLanguageConfig::default()
        }];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings[&doc_id].clone();
        let command = crate::core::lsp_types::LspCommand {
            title: "Fix".to_string(),
            command: "fix.apply".to_string(),
            arguments: Vec::new(),
        };
        let context =
            LspRequestContext::document_position(binding.uri, editor.active_buffer().version, 0, 0);
        let code_action = plugin.execute_lsp_command(
            &binding.instances[0].public_id(),
            &context,
            &command,
            LspCommandOrigin::CodeAction,
            &ctx,
        );
        assert!(!matches!(
            code_action.as_slice(),
            [PluginOutput::Message(message)] if message.contains("feature filters")
        ));
        let workspace = plugin.execute_lsp_command(
            &binding.instances[0].public_id(),
            &context,
            &command,
            LspCommandOrigin::Workspace,
            &ctx,
        );
        assert!(
            matches!(workspace.as_slice(), [PluginOutput::Message(message)] if message.contains("feature filters"))
        );
    }

    #[test]
    fn different_package_roots_create_different_server_instances() {
        let temp = tempdir().unwrap();
        let package_a = temp.path().join("a");
        let package_b = temp.path().join("b");
        fs::create_dir_all(package_a.join("src")).unwrap();
        fs::create_dir_all(package_b.join("src")).unwrap();
        fs::write(package_a.join("tsconfig.json"), "{}").unwrap();
        fs::write(package_b.join("tsconfig.json"), "{}").unwrap();
        let path_a = package_a.join("src/a.ts");
        let path_b = package_b.join("src/b.ts");
        fs::write(&path_a, "const a = 1;\n").unwrap();
        fs::write(&path_b, "const b = 2;\n").unwrap();
        let mut editor = Editor::open(&path_a.to_string_lossy());
        editor.open_file(&path_b.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "ts-ls", &["typescript"])];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        for document in editor.buffers() {
            plugin.rebind_document(document.id, &ctx);
        }
        let roots: HashSet<PathBuf> = plugin
            .doc_bindings
            .values()
            .flat_map(|binding| binding.instances.iter().map(|key| key.root.clone()))
            .collect();
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&fs::canonicalize(package_a).unwrap()));
        assert!(roots.contains(&fs::canonicalize(package_b).unwrap()));
    }

    #[test]
    fn missing_executable_is_retained_for_health_without_start_storm() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("Main.java");
        fs::write(&path, "class Main {}\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![LspServerConfig {
            id: "jdtls".to_string(),
            command: "definitely-not-installed-gargo-test".to_string(),
            languages: vec!["java".to_string()],
            ..LspServerConfig::default()
        }];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let message = plugin.health_message(editor.active_buffer().id, &ctx);
        assert!(message.contains("jdtls"));
        assert!(message.contains("missing executable"));
        assert!(plugin.sync_document(editor.active_buffer().id, &ctx));
    }

    #[test]
    fn goto_definition_opens_local_markdown_link_without_server() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("note.md");
        let target = temp.path().join("target.md");
        let text = "[x](target.md)\n";
        fs::write(&path, text).unwrap();
        fs::write(&target, "target\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().cursors[0] = char_idx(text, "target");
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        let output = plugin.on_command("lsp.goto_definition", &ctx);
        assert!(matches!(
            output.first(),
            Some(PluginOutput::OpenFileAtLsp { path, .. }) if path == &target
        ));
    }

    #[test]
    fn references_are_stably_deduplicated() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();
        let uri = path_to_file_uri(&path).unwrap();
        let output = LspPlugin::references_outputs(&[
            LspLocation {
                uri: uri.clone(),
                line: 2,
                character_utf16: 4,
            },
            LspLocation {
                uri,
                line: 2,
                character_utf16: 4,
            },
        ]);
        assert!(matches!(
            output.first(),
            Some(PluginOutput::OpenFileAtLsp {
                line: 2,
                character_utf16: 4,
                ..
            })
        ));
    }

    #[test]
    fn references_finalize_when_requested_provider_stops_but_not_for_unrelated_stop() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document_position(uri.clone(), generation, 0, 0);
        let first = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let second = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().to_path_buf(),
        };
        let unrelated = ServerInstanceKey {
            definition_index: 2,
            root: temp.path().to_path_buf(),
        };
        let request_key = (uri.clone(), generation);
        plugin.reference_requests.insert(
            request_key.clone(),
            PendingLocations {
                pending: HashSet::from([first.clone(), second.clone()]),
                context: context.clone(),
                locations: Vec::new(),
            },
        );
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let first_output = plugin.handle_instance_event(
            &first,
            LspClientEvent::ReferencesResult {
                request_id: 1,
                context,
                locations: vec![LspLocation {
                    uri,
                    line: 0,
                    character_utf16: 0,
                }],
            },
            &ctx,
        );
        assert!(first_output.is_empty());

        let unrelated_output =
            plugin.handle_instance_event(&unrelated, LspClientEvent::Stopped, &ctx);
        assert!(!unrelated_output.iter().any(|output| matches!(
            output,
            PluginOutput::OpenFileAtLsp { .. } | PluginOutput::OpenLspReferencesPicker { .. }
        )));
        assert_eq!(
            plugin.reference_requests[&request_key].pending,
            HashSet::from([second.clone()])
        );

        let stopped_output = plugin.handle_instance_event(&second, LspClientEvent::Stopped, &ctx);
        assert!(stopped_output.iter().any(|output| matches!(
            output,
            PluginOutput::OpenFileAtLsp {
                line: 0,
                character_utf16: 0,
                ..
            }
        )));
        assert!(!plugin.reference_requests.contains_key(&request_key));
    }

    #[test]
    fn navigation_and_formatting_commands_are_registered_for_the_palette() {
        let temp = tempdir().unwrap();
        let config = config_without_lsp_servers();
        let plugin = LspPlugin::new(&config, temp.path());
        let ids: HashSet<&str> = plugin
            .commands()
            .iter()
            .map(|command| command.id.as_str())
            .collect();

        for id in [
            "lsp.goto_definition",
            "lsp.goto_declaration",
            "lsp.goto_type_definition",
            "lsp.goto_implementation",
            "lsp.format",
            "lsp.format_selection",
            "lsp.rename",
            "lsp.code_actions",
            "lsp.diagnostic_next",
            "lsp.diagnostic_previous",
            "lsp.diagnostics_document",
            "lsp.diagnostics_workspace",
            "lsp.document_symbols",
            "lsp.workspace_symbols",
            "lsp.toggle_inlay_hints",
            "lsp.document_highlights",
            "lsp.toggle_document_highlights",
        ] {
            assert!(ids.contains(id), "missing navigation command {id}");
        }
    }

    #[test]
    fn workspace_edit_wire_versions_are_stamped_only_from_matching_server_ledger() {
        let temp = tempdir().unwrap();
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let uri = "file:///workspace/main.ts".to_string();
        plugin
            .wire_generations
            .insert((key.clone(), uri.clone()), (9, 42));
        let make_edit = |version| crate::core::lsp_types::LspWorkspaceEdit {
            document_changes: vec![crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(
                crate::core::lsp_types::LspTextDocumentEdit {
                    text_document: crate::core::lsp_types::LspVersionedTextDocumentIdentifier {
                        uri: uri.clone(),
                        version: Some(version),
                        editor_generation: None,
                    },
                    edits: Vec::new(),
                },
            )],
        };

        let mut current = make_edit(9);
        plugin.stamp_workspace_edit_versions(&key, &mut current);
        let crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(current) =
            &current.document_changes[0]
        else {
            unreachable!();
        };
        assert_eq!(current.text_document.editor_generation, Some(42));

        let mut stale = make_edit(8);
        plugin.stamp_workspace_edit_versions(&key, &mut stale);
        let crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(stale) =
            &stale.document_changes[0]
        else {
            unreachable!();
        };
        assert_eq!(stale.text_document.editor_generation, None);
    }

    #[test]
    fn formatting_result_becomes_workspace_edit_and_rejects_stale_response() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const  value=1;\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let uri = path_to_file_uri(&path).unwrap();
        let context = crate::core::lsp_types::LspRequestContext::document(
            uri.clone(),
            editor.active_buffer().version,
        );
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let event = || LspClientEvent::DocumentFormattingResult {
            request_id: 1,
            context: context.clone(),
            edits: vec![crate::core::lsp_types::LspTextEdit {
                range: crate::core::lsp_types::LspRange {
                    start: crate::core::lsp_types::LspPosition {
                        line: 0,
                        character_utf16: 0,
                    },
                    end: crate::core::lsp_types::LspPosition {
                        line: 0,
                        character_utf16: 15,
                    },
                },
                new_text: "const value = 1;".to_string(),
            }],
        };

        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let output = plugin.handle_instance_event(&key, event(), &ctx);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ApplyLspWorkspaceEdit { edit, label }]
                if label == "LSP formatting"
                    && matches!(
                        &edit.document_changes[0],
                        crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(document)
                            if document.text_document.uri == uri
                                && document.edits[0].new_text == "const value = 1;"
                    )
        ));

        editor.active_buffer_mut().insert_text_at(0, "// changed\n");
        let stale = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&key, event(), &stale)
                .is_empty()
        );
    }

    #[test]
    fn format_before_save_token_survives_reverse_manual_response_and_failure() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "bad\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let uri = path_to_file_uri(&path).unwrap();
        let mut context = LspRequestContext::document(uri.clone(), editor.active_buffer().version);
        context.request_token = Some(41);
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        plugin.pending_format_before_save.insert(
            41,
            PendingFormatBeforeSave {
                server: key.clone(),
                context: context.clone(),
            },
        );

        let ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(matches!(
            plugin.on_command("lsp.format", &ctx).as_slice(),
            [PluginOutput::Message(message)] if message == "Format-on-save is already pending"
        ));
        let mut manual_context = context.clone();
        manual_context.request_token = None;
        let manual_first = plugin.handle_instance_event(
            &key,
            LspClientEvent::DocumentFormattingResult {
                request_id: 0,
                context: manual_context,
                edits: Vec::new(),
            },
            &ctx,
        );
        assert!(manual_first.is_empty());
        assert!(plugin.pending_format_before_save.contains_key(&41));

        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::DocumentFormattingResult {
                request_id: 1,
                context: context.clone(),
                edits: Vec::new(),
            },
            &ctx,
        );
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::FinishLspFormatBeforeSave {
                context: finished,
                edit: Some(_),
                error: None,
            }] if finished == &context
        ));

        plugin.pending_format_before_save.insert(
            41,
            PendingFormatBeforeSave {
                server: key.clone(),
                context: context.clone(),
            },
        );
        let failure = plugin.handle_instance_event(
            &key,
            LspClientEvent::RequestFailed {
                request_id: 2,
                context: context.clone(),
                method: "textDocument/formatting".to_string(),
                message: "timed out".to_string(),
                completion_candidate_id: None,
                locally_unsupported: false,
            },
            &ctx,
        );
        assert!(matches!(
            failure.as_slice(),
            [PluginOutput::FinishLspFormatBeforeSave {
                context: finished,
                edit: None,
                error: Some(error),
            }] if finished == &context && error == "timed out"
        ));
        assert!(plugin.pending_format_before_save.is_empty());
    }

    #[test]
    fn range_formatting_result_is_rejected_after_selection_moves() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "first second\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        for _ in 0..5 {
            editor.active_buffer_mut().extend_right();
        }
        let uri = path_to_file_uri(&path).unwrap();
        let requested_range = crate::core::lsp_types::LspRange {
            start: crate::core::lsp_types::LspPosition {
                line: 0,
                character_utf16: 0,
            },
            end: crate::core::lsp_types::LspPosition {
                line: 0,
                character_utf16: 5,
            },
        };
        let context = crate::core::lsp_types::LspRequestContext::document_range(
            uri,
            editor.active_buffer().version,
            requested_range,
        );
        let event = || LspClientEvent::RangeFormattingResult {
            request_id: 2,
            context: context.clone(),
            edits: Vec::new(),
        };
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };

        let current = PluginContext::new(&editor, temp.path(), &config);
        assert_eq!(
            plugin.handle_instance_event(&key, event(), &current).len(),
            1
        );

        let document = editor.active_buffer_mut();
        document.clear_anchor();
        document.cursors[0] = 6;
        for _ in 0..6 {
            document.extend_right();
        }
        assert_eq!(document.version, context.generation);
        let moved = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&key, event(), &moved)
                .is_empty()
        );
    }

    #[test]
    fn declaration_result_uses_multi_location_picker_and_rejects_cursor_staleness() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("main.ts");
        let first = temp.path().join("first.ts");
        let second = temp.path().join("second.ts");
        fs::write(&source, "const value = make();\n").unwrap();
        fs::write(&first, "export const make = 1;\n").unwrap();
        fs::write(&second, "export const make = 2;\n").unwrap();
        let mut editor = Editor::open(&source.to_string_lossy());
        editor.active_buffer_mut().set_cursor(0);
        let context = crate::core::lsp_types::LspRequestContext::document_position(
            path_to_file_uri(&source).unwrap(),
            editor.active_buffer().version,
            0,
            0,
        );
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let event = || LspClientEvent::DeclarationResult {
            request_id: 1,
            context: context.clone(),
            locations: vec![
                LspLocation {
                    uri: path_to_file_uri(&first).unwrap(),
                    line: 1,
                    character_utf16: 2,
                },
                LspLocation {
                    uri: path_to_file_uri(&second).unwrap(),
                    line: 3,
                    character_utf16: 4,
                },
            ],
        };

        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let output = plugin.handle_instance_event(&key, event(), &ctx);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::OpenLspReferencesPicker { caller_label, locations }]
                if caller_label == "LSP: Go to Declaration" && locations.len() == 2
        ));

        editor.active_buffer_mut().set_cursor(1);
        let moved = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&key, event(), &moved)
                .is_empty()
        );
    }

    #[test]
    fn cursor_move_without_edit_rejects_position_sensitive_response() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const answer = 42;\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context =
            crate::core::lsp_types::LspRequestContext::document_position(uri, generation, 0, 0);
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());

        let initial = PluginContext::new(&editor, temp.path(), &config);
        assert!(LspPlugin::response_is_current(&initial, &context));

        editor.active_buffer_mut().set_cursor(6);
        let moved = PluginContext::new(&editor, temp.path(), &config);
        assert!(!LspPlugin::response_is_current(&moved, &context));
        let resolve_context = crate::core::lsp_types::LspRequestContext::document(
            path_to_file_uri(&path).unwrap(),
            generation,
        );
        assert!(LspPlugin::response_is_current(&moved, &resolve_context));
        let output = plugin.handle_instance_event(
            &ServerInstanceKey {
                definition_index: 0,
                root: temp.path().to_path_buf(),
            },
            LspClientEvent::CompletionResult {
                request_id: 1,
                context,
                completion: crate::core::lsp_types::LspCompletionResult {
                    is_incomplete: false,
                    items: vec![LspCompletionItem {
                        label: "stale".to_string(),
                        ..LspCompletionItem::default()
                    }],
                },
            },
            &moved,
        );
        assert!(output.is_empty());
        assert!(plugin.completion_cache.is_empty());
    }

    #[test]
    fn dismissed_completion_ignores_late_result_until_a_fresh_request() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "answer").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.mode = Mode::Insert;
        editor.active_buffer_mut().set_cursor(6);
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let request_context = LspRequestContext::document_position(uri.clone(), generation, 0, 6);
        let completion_context = LspCompletionContext {
            uri: uri.clone(),
            generation,
            line: 0,
            character_utf16: 6,
        };
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(
            temp.path(),
            "completion-server",
            &["typescript"],
        )];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let key = plugin.doc_bindings[&editor.active_buffer().id].instances[0].clone();
        let (handle, _commands) = LspClientHandle::test_channel();
        plugin.instances.insert(
            key.clone(),
            LspServerRuntime {
                handle: Some(handle),
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    completion: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );

        plugin.pending_completion.insert(
            editor.active_buffer().id,
            ScheduledRequest {
                generation,
                due: Instant::now(),
                completion: Some(CompletionRequestOptions {
                    trigger_kind: 1,
                    trigger_character: None,
                    incomplete_instances: None,
                }),
            },
        );
        plugin.dismiss_completion_session(&completion_context);
        assert!(
            !plugin
                .pending_completion
                .contains_key(&editor.active_buffer().id)
        );

        let result = || LspClientEvent::CompletionResult {
            request_id: 1,
            context: request_context.clone(),
            completion: crate::core::lsp_types::LspCompletionResult {
                is_incomplete: false,
                items: vec![LspCompletionItem {
                    label: "answer".to_string(),
                    ..LspCompletionItem::default()
                }],
            },
        };
        assert!(
            plugin
                .handle_instance_event(&key, result(), &ctx)
                .is_empty(),
            "a result arriving after modal dismissal must stay hidden"
        );
        assert!(plugin.completion_cache.is_empty());

        assert_eq!(
            plugin.request_feature(
                editor.active_buffer().id,
                LspFeature::Completion,
                &ctx,
                Some(CompletionRequestOptions {
                    trigger_kind: 1,
                    trigger_character: None,
                    incomplete_instances: None,
                }),
            ),
            1
        );
        assert!(!plugin.dismissed_completion_contexts.contains_key(&uri));
        assert!(matches!(
            plugin.handle_instance_event(&key, result(), &ctx).as_slice(),
            [PluginOutput::ShowLspCompletions { items, .. }] if items.len() == 1
        ));
    }

    #[test]
    fn buffer_switch_rejects_response_for_inactive_document() {
        let temp = tempdir().unwrap();
        let first_path = temp.path().join("first.ts");
        let second_path = temp.path().join("second.ts");
        fs::write(&first_path, "const first = 1;\n").unwrap();
        fs::write(&second_path, "const second = 2;\n").unwrap();
        let mut editor = Editor::open(&first_path.to_string_lossy());
        let context = crate::core::lsp_types::LspRequestContext::document_position(
            path_to_file_uri(&first_path).unwrap(),
            editor.active_buffer().version,
            0,
            0,
        );
        editor.open_file(&second_path.to_string_lossy());
        let config = config_without_lsp_servers();
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        assert!(!LspPlugin::response_is_current(&ctx, &context));
    }

    #[test]
    fn completion_results_from_multiple_servers_merge_for_same_position() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "answer\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().set_cursor(6);
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = crate::core::lsp_types::LspRequestContext::document_position(
            uri.clone(),
            generation,
            0,
            6,
        );
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let first_key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let second_key = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().to_path_buf(),
        };
        plugin.doc_bindings.insert(
            editor.active_buffer().id,
            DocumentBinding {
                uri: uri.clone(),
                internal_language_id: "typescript".to_string(),
                wire_language_id: "typescript".to_string(),
                instances: vec![first_key.clone(), second_key.clone()],
                feature_policies: HashMap::new(),
            },
        );
        let completion = |label: &str| LspClientEvent::CompletionResult {
            request_id: 1,
            context: context.clone(),
            completion: crate::core::lsp_types::LspCompletionResult {
                is_incomplete: false,
                items: vec![LspCompletionItem {
                    label: label.to_string(),
                    ..LspCompletionItem::default()
                }],
            },
        };

        let first = plugin.handle_instance_event(&first_key, completion("alpha"), &ctx);
        assert!(matches!(
            first.as_slice(),
            [PluginOutput::ShowLspCompletions { items, .. }] if items.len() == 1
        ));
        let second = plugin.handle_instance_event(&second_key, completion("beta"), &ctx);
        assert!(matches!(
            second.as_slice(),
            [PluginOutput::ShowLspCompletions { items, .. }]
                if items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>()
                    == ["alpha", "beta"]
        ));
        assert_eq!(plugin.completion_cache.len(), 1);
        assert!(
            plugin
                .completion_cache
                .contains_key(&(uri, generation, 0, 6))
        );
    }

    #[test]
    fn completion_duplicate_winner_is_independent_of_response_arrival_order() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "shared\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().set_cursor(6);
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document_position(uri.clone(), generation, 0, 6);
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "definition-zero", &["typescript"]),
            executable_server(temp.path(), "definition-one", &["typescript"]),
        ];
        // The language catalog, not definition declaration order, owns feature
        // priority. This deliberately reverses the definition indexes.
        config.lsp.languages = vec![crate::config::LspLanguageConfig {
            id: "typescript".to_string(),
            language_servers: Some(vec!["definition-one".into(), "definition-zero".into()]),
            ..crate::config::LspLanguageConfig::default()
        }];
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        let run = |preferred_arrives_first: bool| {
            let mut plugin = LspPlugin::new(&config, temp.path());
            plugin.rebind_document(editor.active_buffer().id, &ctx);
            let binding = plugin.doc_bindings[&editor.active_buffer().id].clone();
            let preferred = binding.instances[0].clone();
            let fallback = binding.instances[1].clone();
            assert_eq!(preferred.definition_index, 1);
            assert_eq!(fallback.definition_index, 0);
            plugin.instances.insert(
                preferred.clone(),
                LspServerRuntime {
                    handle: None,
                    state: RuntimeState::Running,
                    capabilities: Some(LspServerCapabilitySummary {
                        completion: true,
                        completion_resolve: true,
                        ..LspServerCapabilitySummary::default()
                    }),
                    retry_after: None,
                    expecting_restart_stop: false,
                },
            );
            plugin.instances.insert(
                fallback.clone(),
                LspServerRuntime {
                    handle: None,
                    state: RuntimeState::Running,
                    capabilities: Some(LspServerCapabilitySummary {
                        completion: true,
                        completion_resolve: false,
                        ..LspServerCapabilitySummary::default()
                    }),
                    retry_after: None,
                    expecting_restart_stop: false,
                },
            );

            let order = if preferred_arrives_first {
                vec![preferred.clone(), fallback]
            } else {
                vec![fallback, preferred.clone()]
            };
            let mut fallback_candidate_id = None;
            for key in order {
                let is_preferred = key == preferred;
                let duplicate = LspCompletionItem {
                    label: "shared".to_string(),
                    detail: Some("same identity".to_string()),
                    documentation: Some(if is_preferred {
                        "preferred documentation".to_string()
                    } else {
                        "fallback documentation".to_string()
                    }),
                    sort_text: Some(if is_preferred { "z" } else { "0" }.to_string()),
                    insert_text: Some("shared".to_string()),
                    ..LspCompletionItem::default()
                };
                let unique = LspCompletionItem {
                    label: if is_preferred {
                        "alpha".to_string()
                    } else {
                        "omega".to_string()
                    },
                    sort_text: Some(if is_preferred { "a" } else { "m" }.to_string()),
                    ..LspCompletionItem::default()
                };
                let _ = plugin.handle_instance_event(
                    &key,
                    LspClientEvent::CompletionResult {
                        request_id: 1,
                        context: context.clone(),
                        completion: crate::core::lsp_types::LspCompletionResult {
                            is_incomplete: false,
                            items: vec![duplicate, unique],
                        },
                    },
                    &ctx,
                );
                if !is_preferred {
                    fallback_candidate_id = plugin.completion_cache
                        [&(uri.clone(), generation, 0, 6)]
                        .iter()
                        .find(|item| item.label == "shared")
                        .map(|item| item.candidate_id);
                }
            }
            (
                plugin.completion_cache[&(uri.clone(), generation, 0, 6)].clone(),
                fallback_candidate_id,
                preferred.definition_index,
            )
        };

        let (preferred_first, _, preferred_definition_index) = run(true);
        let (preferred_last, fallback_candidate_id, _) = run(false);
        let summarize = |items: &[LspCompletionItem]| {
            items
                .iter()
                .map(|item| {
                    (
                        item.label.clone(),
                        item.documentation.clone(),
                        item.sort_text.clone(),
                        item.source_server
                            .as_ref()
                            .map(|server| server.definition_index),
                        item.resolve_available,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(summarize(&preferred_first), summarize(&preferred_last));
        assert_eq!(
            preferred_last
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "omega", "shared"],
            "the winning candidate keeps its sort_text ordering"
        );
        let winner = preferred_last
            .iter()
            .find(|item| item.label == "shared")
            .expect("deduplicated winner");
        assert_eq!(
            winner.documentation.as_deref(),
            Some("preferred documentation")
        );
        assert_eq!(
            winner
                .source_server
                .as_ref()
                .map(|server| server.definition_index),
            Some(preferred_definition_index)
        );
        assert!(winner.resolve_available);
        assert!(!winner.resolved);
        assert_eq!(
            fallback_candidate_id,
            Some(winner.candidate_id),
            "replacing a late preferred duplicate preserves candidate identity"
        );
    }

    #[test]
    fn completion_keeps_same_provider_candidates_with_distinct_text_edits() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "item\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().set_cursor(4);
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document_position(uri.clone(), generation, 0, 4);
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        plugin.doc_bindings.insert(
            editor.active_buffer().id,
            DocumentBinding {
                uri,
                internal_language_id: "typescript".to_string(),
                wire_language_id: "typescript".to_string(),
                instances: vec![key.clone()],
                feature_policies: HashMap::new(),
            },
        );
        let edit = |start, new_text: &str| crate::core::lsp_types::LspTextEdit {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: start,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 4,
                },
            },
            new_text: new_text.to_string(),
        };
        let item = |text_edit, data| LspCompletionItem {
            label: "item".to_string(),
            detail: Some("same detail".to_string()),
            insert_text: Some("item".to_string()),
            text_edit: Some(text_edit),
            data: Some(data),
            ..LspCompletionItem::default()
        };
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::CompletionResult {
                request_id: 1,
                context,
                completion: crate::core::lsp_types::LspCompletionResult {
                    is_incomplete: false,
                    items: vec![
                        item(edit(0, "item"), serde_json::json!({ "choice": 1 })),
                        item(edit(2, "item!"), serde_json::json!({ "choice": 2 })),
                    ],
                },
            },
            &ctx,
        );
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ShowLspCompletions { items, .. }]
                if items.len() == 2
                    && items[0].candidate_id != items[1].candidate_id
                    && items[0].text_edit != items[1].text_edit
        ));
    }

    #[test]
    fn completion_resolve_replaces_exact_candidate_and_deferred_accept_uses_resolved_item() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "answer\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().set_cursor(6);
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let request_context = LspRequestContext::document_position(uri.clone(), generation, 0, 6);
        let completion_context = LspCompletionContext {
            uri: uri.clone(),
            generation,
            line: 0,
            character_utf16: 6,
        };
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        plugin.instances.insert(
            key.clone(),
            LspServerRuntime {
                handle: None,
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    completion: true,
                    completion_resolve: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        plugin.doc_bindings.insert(
            editor.active_buffer().id,
            DocumentBinding {
                uri: uri.clone(),
                internal_language_id: "typescript".to_string(),
                wire_language_id: "typescript".to_string(),
                instances: vec![key.clone()],
                feature_policies: HashMap::new(),
            },
        );
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::CompletionResult {
                request_id: 1,
                context: request_context.clone(),
                completion: crate::core::lsp_types::LspCompletionResult {
                    is_incomplete: true,
                    items: vec![LspCompletionItem {
                        label: "answer".to_string(),
                        data: Some(serde_json::json!({ "id": 7 })),
                        ..LspCompletionItem::default()
                    }],
                },
            },
            &ctx,
        );
        let candidate = match output.as_slice() {
            [PluginOutput::ShowLspCompletions { items, .. }] => items[0].clone(),
            other => panic!("unexpected completion output: {other:?}"),
        };
        assert_ne!(candidate.candidate_id, 0);
        assert_eq!(candidate.source_server, Some(key.public_id()));
        assert!(candidate.resolve_available);
        assert!(!candidate.resolved);
        assert!(
            plugin.incomplete_completion_sessions[&uri]
                .instances
                .contains(&key)
        );

        plugin
            .completion_resolve_pending
            .insert(candidate.candidate_id, completion_context.clone());
        plugin
            .completion_accept_after_resolve
            .insert(candidate.candidate_id);
        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::CompletionResolveResult {
                request_id: 2,
                context: request_context,
                candidate_id: candidate.candidate_id,
                item: Box::new(LspCompletionItem {
                    label: "answer".to_string(),
                    detail: Some("resolved detail".to_string()),
                    ..LspCompletionItem::default()
                }),
            },
            &ctx,
        );
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ApplyResolvedLspCompletion { context, item }]
                if context == &completion_context
                    && item.candidate_id == candidate.candidate_id
                    && item.resolved
                    && item.detail.as_deref() == Some("resolved detail")
        ));
        let cached = &plugin.completion_cache[&(uri, generation, 0, 6)][0];
        assert!(cached.resolved);
        assert_eq!(cached.candidate_id, candidate.candidate_id);
    }

    #[test]
    fn incomplete_completion_retrigger_targets_every_incomplete_server() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.mode = Mode::Insert;
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["typescript"]),
            executable_server(temp.path(), "second-ls", &["typescript"]),
            executable_server(temp.path(), "complete-ls", &["typescript"]),
        ];
        let mut plugin = LspPlugin::new(&config, temp.path());
        {
            let ctx = PluginContext::new(&editor, temp.path(), &config);
            plugin.rebind_document(editor.active_buffer().id, &ctx);
        }
        let doc_id = editor.active_buffer().id;
        let binding = plugin.doc_bindings[&doc_id].clone();
        let incomplete: HashSet<_> = binding.instances.iter().take(2).cloned().collect();
        assert_eq!(incomplete.len(), 2);
        plugin.incomplete_completion_sessions.insert(
            binding.uri.clone(),
            IncompleteCompletionSession {
                context: LspCompletionContext {
                    uri: binding.uri,
                    generation: editor.active_buffer().version,
                    line: 0,
                    character_utf16: 5,
                },
                instances: incomplete.clone(),
            },
        );

        editor.active_buffer_mut().insert_char('x');
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let _ = plugin.schedule_automatic_requests(doc_id, &ctx);
        let request = plugin.pending_completion.get(&doc_id).unwrap();
        let completion = request.completion.as_ref().unwrap();
        assert_eq!(completion.trigger_kind, 3);
        assert_eq!(completion.trigger_character, None);
        assert_eq!(completion.incomplete_instances.as_ref(), Some(&incomplete));
        for key in &binding.instances[..2] {
            assert_eq!(completion.trigger_for(key), (3, None));
        }
        assert_eq!(completion.trigger_for(&binding.instances[2]), (1, None));

        let current_context = plugin.incomplete_completion_sessions
            [&plugin.doc_bindings[&doc_id].uri]
            .context
            .clone();
        plugin.dismiss_completion_session(&current_context);
        assert!(plugin.incomplete_completion_sessions.is_empty());
    }

    #[test]
    fn completion_resolve_failure_deferred_accept_applies_original_candidate() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let context = LspCompletionContext {
            uri: uri.clone(),
            generation: editor.active_buffer().version,
            line: 0,
            character_utf16: 0,
        };
        plugin
            .completion_resolve_pending
            .insert(11, context.clone());
        plugin
            .completion_resolve_pending
            .insert(12, context.clone());
        plugin.completion_accept_after_resolve.extend([11, 12]);
        let request_context = LspPlugin::completion_request_context(&context);
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        plugin.completion_cache.insert(
            (
                uri.clone(),
                context.generation,
                context.line,
                context.character_utf16,
            ),
            vec![
                LspCompletionItem {
                    candidate_id: 11,
                    source_server: Some(key.public_id()),
                    resolve_available: true,
                    label: "first".to_string(),
                    insert_text: Some("first()".to_string()),
                    data: Some(serde_json::json!({ "resolve": 11 })),
                    ..LspCompletionItem::default()
                },
                LspCompletionItem {
                    candidate_id: 12,
                    source_server: Some(key.public_id()),
                    resolve_available: true,
                    label: "second".to_string(),
                    ..LspCompletionItem::default()
                },
            ],
        );
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::RequestFailed {
                request_id: 8,
                context: request_context,
                method: "completionItem/resolve".to_string(),
                message: "resolve failed".to_string(),
                completion_candidate_id: Some(11),
                locally_unsupported: false,
            },
            &ctx,
        );

        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ApplyResolvedLspCompletion {
                context: output_context,
                item,
            }] if output_context == &context
                && item.candidate_id == 11
                && item.source_server == Some(key.public_id())
                && item.resolve_available
                && item.resolved
                && item.label == "first"
                && item.insert_text.as_deref() == Some("first()")
                && item.data == Some(serde_json::json!({ "resolve": 11 }))
        ));
        assert!(!plugin.completion_resolve_pending.contains_key(&11));
        assert!(!plugin.completion_accept_after_resolve.contains(&11));
        assert_eq!(plugin.completion_resolve_pending.get(&12), Some(&context));
        assert!(plugin.completion_accept_after_resolve.contains(&12));
        let cached = &plugin.completion_cache[&(
            uri,
            context.generation,
            context.line,
            context.character_utf16,
        )];
        assert!(cached[0].resolved);
        assert!(!cached[1].resolved);
    }

    #[test]
    fn completion_resolve_failure_prefetch_refreshes_resolved_fallback_without_retry() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let context = LspCompletionContext {
            uri: uri.clone(),
            generation: editor.active_buffer().version,
            line: 0,
            character_utf16: 0,
        };
        let request_context = LspPlugin::completion_request_context(&context);
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let cache_key = (
            uri,
            context.generation,
            context.line,
            context.character_utf16,
        );
        plugin.completion_cache.insert(
            cache_key.clone(),
            vec![LspCompletionItem {
                candidate_id: 21,
                source_server: Some(key.public_id()),
                resolve_available: true,
                label: "fallback".to_string(),
                detail: Some("unresolved detail".to_string()),
                ..LspCompletionItem::default()
            }],
        );
        plugin
            .completion_resolve_pending
            .insert(21, context.clone());
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        let output = plugin.handle_instance_event(
            &key,
            LspClientEvent::RequestFailed {
                request_id: 9,
                context: request_context,
                method: "completionItem/resolve".to_string(),
                message: "resolve failed".to_string(),
                completion_candidate_id: Some(21),
                locally_unsupported: false,
            },
            &ctx,
        );

        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ShowLspCompletions {
                context: output_context,
                items,
            }] if output_context == &context
                && items.len() == 1
                && items[0].candidate_id == 21
                && items[0].source_server == Some(key.public_id())
                && items[0].resolve_available
                && items[0].resolved
                && items[0].detail.as_deref() == Some("unresolved detail")
        ));
        assert!(!plugin.completion_resolve_pending.contains_key(&21));
        let fallback = plugin.completion_cache[&cache_key][0].clone();
        assert!(fallback.resolved);

        let retry_output = plugin.request_completion_resolve(&context, &fallback, false, &ctx);
        assert!(retry_output.is_empty());
        assert!(!plugin.completion_resolve_pending.contains_key(&21));
    }

    #[test]
    fn late_completion_resolve_failure_from_replaced_source_keeps_winner_pending() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let context = LspCompletionContext {
            uri: uri.clone(),
            generation: editor.active_buffer().version,
            line: 0,
            character_utf16: 0,
        };
        let request_context = LspPlugin::completion_request_context(&context);
        let replaced_source = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let winner = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().to_path_buf(),
        };
        let cache_key = (
            uri,
            context.generation,
            context.line,
            context.character_utf16,
        );
        let winner_candidate = LspCompletionItem {
            candidate_id: 31,
            source_server: Some(winner.public_id()),
            resolve_available: true,
            label: "winner".to_string(),
            ..LspCompletionItem::default()
        };
        plugin
            .completion_cache
            .insert(cache_key.clone(), vec![winner_candidate.clone()]);
        plugin
            .completion_resolve_pending
            .insert(31, context.clone());
        plugin.completion_accept_after_resolve.insert(31);
        let ctx = PluginContext::new(&editor, temp.path(), &config);

        let output = plugin.handle_instance_event(
            &replaced_source,
            LspClientEvent::RequestFailed {
                request_id: 10,
                context: request_context,
                method: "completionItem/resolve".to_string(),
                message: "late failure".to_string(),
                completion_candidate_id: Some(31),
                locally_unsupported: false,
            },
            &ctx,
        );

        assert!(output.is_empty());
        assert_eq!(plugin.completion_resolve_pending.get(&31), Some(&context));
        assert!(plugin.completion_accept_after_resolve.contains(&31));
        assert_eq!(plugin.completion_cache[&cache_key], vec![winner_candidate]);
    }

    #[test]
    fn wildcard_matching_supports_required_root_patterns() {
        assert!(wildcard_matches("*.gradle", "build.gradle"));
        assert!(wildcard_matches("pom.?ml", "pom.xml"));
        assert!(!wildcard_matches("*.gradle", "pom.xml"));
    }

    #[test]
    fn diagnostics_merge_by_server_order_and_clear_independently() {
        let config = config_without_lsp_servers();
        let root = PathBuf::from("/workspace");
        let mut plugin = LspPlugin::new(&config, &root);
        let first = ServerInstanceKey {
            definition_index: 0,
            root: root.clone(),
        };
        let second = ServerInstanceKey {
            definition_index: 1,
            root,
        };
        let uri = "file:///workspace/main.ts".to_string();
        plugin.instance_order = vec![first.clone(), second.clone()];
        plugin.diagnostics_by_instance.insert(
            (first.clone(), uri.clone()),
            PublishedDiagnostics {
                version: Some(3),
                diagnostics: vec![test_diagnostic(2, 1, "first")],
            },
        );
        plugin.diagnostics_by_instance.insert(
            (second, uri.clone()),
            PublishedDiagnostics {
                version: Some(3),
                diagnostics: vec![
                    test_diagnostic(2, 1, "first"),
                    test_diagnostic(4, 0, "second"),
                ],
            },
        );

        let (version, merged) = plugin.merged_diagnostics_for_uri(&uri);
        assert_eq!(version, Some(3));
        assert_eq!(
            merged
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );

        let output = plugin.clear_instance_diagnostics(&first);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::SetDiagnostics { diagnostics, .. }]
                if diagnostics.len() == 2
        ));
    }

    #[test]
    fn diagnostic_navigation_wraps_and_document_picker_keeps_details() {
        let config = config_without_lsp_servers();
        let root = PathBuf::from("/workspace");
        let mut plugin = LspPlugin::new(&config, &root);
        let key = ServerInstanceKey {
            definition_index: 0,
            root,
        };
        let uri = "file:///workspace/main.ts".to_string();
        let mut first = test_diagnostic(1, 2, "first");
        first.related_information = vec![crate::core::lsp_types::LspDiagnosticRelatedInformation {
            uri: "file:///workspace/lib.ts".to_string(),
            range: crate::core::lsp_types::LspRange::default(),
            message: "related".to_string(),
        }];
        plugin.instance_order.push(key.clone());
        plugin.diagnostics_by_instance.insert(
            (key, uri.clone()),
            PublishedDiagnostics {
                version: None,
                diagnostics: vec![first, test_diagnostic(5, 0, "last")],
            },
        );

        let next = plugin.diagnostic_outputs("lsp.diagnostic_next", Some(&uri), (5, 0));
        assert!(matches!(
            next.as_slice(),
            [PluginOutput::OpenFileAtLsp {
                line: 1,
                character_utf16: 2,
                ..
            }]
        ));
        let previous = plugin.diagnostic_outputs("lsp.diagnostic_previous", Some(&uri), (1, 2));
        assert!(matches!(
            previous.as_slice(),
            [PluginOutput::OpenFileAtLsp {
                line: 5,
                character_utf16: 0,
                ..
            }]
        ));
        let picker = plugin.diagnostic_outputs("lsp.diagnostics_document", Some(&uri), (0, 0));
        assert!(matches!(
            picker.as_slice(),
            [PluginOutput::OpenLspDiagnosticsPicker { diagnostics, .. }]
                if diagnostics.len() == 2
                    && diagnostics[0].detail_lines.iter().any(|line| line.contains("related"))
        ));
    }

    #[test]
    fn versioned_stale_diagnostics_are_rejected_and_empty_publication_clears() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = 1;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let uri = path_to_file_uri(&path).unwrap();
        let editor_generation = editor.active_buffer().version;
        let wire_version = 7_i64;
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(
            temp.path(),
            "diagnostic-ls",
            &["typescript"],
        )];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        plugin.rebind_document(editor.active_buffer().id, &ctx);
        let key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        plugin.instance_order.push(key.clone());
        plugin.wire_generations.insert(
            (key.clone(), uri.clone()),
            (wire_version, editor_generation),
        );

        let stale = plugin.handle_instance_event(
            &key,
            LspClientEvent::PublishDiagnostics {
                uri: uri.clone(),
                version: Some(wire_version - 1),
                diagnostics: vec![test_diagnostic(0, 0, "stale")],
            },
            &ctx,
        );
        assert!(stale.is_empty());
        assert!(plugin.diagnostics_by_instance.is_empty());

        let current = plugin.handle_instance_event(
            &key,
            LspClientEvent::PublishDiagnostics {
                uri: uri.clone(),
                version: Some(wire_version),
                diagnostics: vec![test_diagnostic(0, 0, "current")],
            },
            &ctx,
        );
        assert!(matches!(
            current.as_slice(),
            [PluginOutput::SetDiagnostics { diagnostics, .. }]
                if diagnostics[0].server_id.as_deref() == Some("diagnostic-ls")
        ));

        let cleared = plugin.handle_instance_event(
            &key,
            LspClientEvent::PublishDiagnostics {
                uri,
                version: Some(wire_version),
                diagnostics: Vec::new(),
            },
            &ctx,
        );
        assert!(matches!(
            cleared.as_slice(),
            [PluginOutput::ClearDiagnostics { .. }]
        ));
    }

    #[test]
    fn symbol_picker_entries_keep_hierarchy_and_deduplicate_servers() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("Main.java");
        fs::write(&path, "class Main {}\n").unwrap();
        let uri = path_to_file_uri(&path).unwrap();
        let range = crate::core::lsp_types::LspRange {
            start: crate::core::lsp_types::LspPosition {
                line: 0,
                character_utf16: 6,
            },
            end: crate::core::lsp_types::LspPosition {
                line: 0,
                character_utf16: 10,
            },
        };
        let symbol = LspSymbol {
            name: "Main".to_string(),
            detail: Some("class Main".to_string()),
            kind: Some(5),
            uri,
            range,
            selection_range: range,
            container_name: Some("package".to_string()),
            depth: 1,
        };

        let output =
            LspPlugin::symbols_output("LSP: Document Symbols", vec![symbol.clone(), symbol]);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::OpenLspSymbolPicker { entries, .. }]
                if entries.len() == 1
                    && entries[0].label.starts_with("  Main [class]")
                    && entries[0].line == 0
                    && entries[0].character_utf16 == 6
        ));
    }

    #[test]
    fn inlay_hint_response_is_rejected_after_viewport_scroll() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        let text = (0..240)
            .map(|line| format!("const value{line} = {line};\n"))
            .collect::<String>();
        fs::write(&path, text).unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let original_range = inlay_hint_range(editor.active_buffer());
        let request = LspRequestContext::document_range(uri, generation, original_range);
        {
            let ctx = PluginContext::new(&editor, temp.path(), &config);
            assert!(LspPlugin::inlay_response_is_current(&ctx, &request));
        }

        editor.active_buffer_mut().scroll_offset = 20;
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(!LspPlugin::inlay_response_is_current(&ctx, &request));
    }

    #[test]
    fn document_highlights_merge_servers_and_reject_moved_cursor() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = value + 1;\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document_position(uri.clone(), generation, 0, 0);
        let request_key = (uri, generation, 0, 0);
        let read = crate::core::lsp_types::LspDocumentHighlight {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 6,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 11,
                },
            },
            kind: crate::core::lsp_types::LspDocumentHighlightKind::Read,
        };
        let write = crate::core::lsp_types::LspDocumentHighlight {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 14,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 19,
                },
            },
            kind: crate::core::lsp_types::LspDocumentHighlightKind::Write,
        };
        let first_key = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let second_key = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().to_path_buf(),
        };
        plugin.document_highlight_requests.insert(
            request_key,
            PendingDocumentHighlights {
                pending: HashSet::from([first_key.clone(), second_key.clone()]),
                context: context.clone(),
                ..PendingDocumentHighlights::default()
            },
        );
        let event = |highlights| LspClientEvent::DocumentHighlightsResult {
            request_id: 1,
            context: context.clone(),
            highlights,
        };

        let ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&first_key, event(vec![read]), &ctx)
                .is_empty()
        );
        let output = plugin.handle_instance_event(&second_key, event(vec![read, write]), &ctx);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::SetLspDocumentHighlights { highlights, .. }]
                if highlights == &vec![read, write]
        ));

        editor.active_buffer_mut().set_cursor(1);
        let moved = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&first_key, event(vec![read]), &moved)
                .is_empty()
        );
    }

    #[test]
    fn cursor_poll_clears_old_document_highlights_before_debounced_refresh() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value + value\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let doc_id = editor.active_buffer().id;
        let uri = path_to_file_uri(&path).unwrap();
        plugin.doc_bindings.insert(
            doc_id,
            DocumentBinding {
                uri: uri.clone(),
                internal_language_id: "typescript".to_string(),
                wire_language_id: "typescript".to_string(),
                instances: Vec::new(),
                feature_policies: HashMap::new(),
            },
        );
        plugin.last_document_highlight_cursor = Some((doc_id, 0, 0, 0));
        editor.active_buffer_mut().set_cursor(1);

        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let output = plugin.poll(&ctx);

        assert!(matches!(
            output.as_slice(),
            [PluginOutput::ClearLspDocumentHighlights { uri: cleared }] if cleared == &uri
        ));
        assert!(plugin.pending_document_highlight.contains_key(&doc_id));
    }

    #[test]
    fn pull_diagnostics_use_distinct_filters_and_retain_unchanged_reports() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value: string = 1;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "pull-ls", &["typescript"])];
        config.lsp.languages = vec![crate::config::LspLanguageConfig {
            id: "typescript".to_string(),
            language_id: None,
            roots: None,
            language_servers: Some(vec![LspLanguageServerRef::Features(
                crate::config::LspLanguageServerFeatures {
                    name: "pull-ls".to_string(),
                    only_features: Some(vec!["pull-diagnostics".to_string()]),
                    except_features: None,
                },
            )]),
        }];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings[&doc_id].clone();
        let key = binding.instances[0].clone();
        let generation = editor.active_buffer().version;
        plugin
            .wire_generations
            .insert((key.clone(), binding.uri.clone()), (3, generation));

        assert_eq!(
            plugin.feature_instances(doc_id, LspFeature::PullDiagnostics),
            std::slice::from_ref(&key)
        );
        assert!(
            plugin
                .feature_instances(doc_id, LspFeature::Diagnostics)
                .is_empty()
        );
        let denied_push = plugin.handle_instance_event(
            &key,
            LspClientEvent::PublishDiagnostics {
                uri: binding.uri.clone(),
                version: None,
                diagnostics: vec![test_diagnostic(0, 0, "push denied")],
            },
            &ctx,
        );
        assert!(denied_push.is_empty());

        let request_context = LspRequestContext::document(binding.uri.clone(), generation);
        let accepted = plugin.handle_instance_event(
            &key,
            LspClientEvent::PullDiagnosticsResult {
                request_id: 1,
                context: request_context.clone(),
                result_id: Some("result-1".to_string()),
                unchanged: false,
                diagnostics: vec![test_diagnostic(0, 6, "pull accepted")],
            },
            &ctx,
        );
        assert!(matches!(
            accepted.as_slice(),
            [PluginOutput::SetDiagnostics { version: Some(3), diagnostics, .. }]
                if diagnostics.len() == 1
                    && diagnostics[0].server_id.as_deref() == Some("pull-ls")
        ));

        let unchanged = plugin.handle_instance_event(
            &key,
            LspClientEvent::PullDiagnosticsResult {
                request_id: 2,
                context: request_context,
                result_id: Some("result-1".to_string()),
                unchanged: true,
                diagnostics: Vec::new(),
            },
            &ctx,
        );
        assert!(unchanged.is_empty());
        assert_eq!(plugin.diagnostics_for_uri(&binding.uri).len(), 1);

        let stale = plugin.handle_instance_event(
            &key,
            LspClientEvent::PullDiagnosticsResult {
                request_id: 3,
                context: LspRequestContext::document(binding.uri.clone(), generation + 1),
                result_id: Some("stale".to_string()),
                unchanged: false,
                diagnostics: vec![test_diagnostic(1, 0, "stale")],
            },
            &ctx,
        );
        assert!(stale.is_empty());
        assert_eq!(plugin.diagnostics_for_uri(&binding.uri).len(), 1);

        plugin
            .doc_bindings
            .get_mut(&doc_id)
            .expect("binding")
            .feature_policies
            .insert(key.clone(), ServerFeaturePolicy::default());
        let merged = plugin.handle_instance_event(
            &key,
            LspClientEvent::PublishDiagnostics {
                uri: binding.uri.clone(),
                version: None,
                diagnostics: vec![test_diagnostic(2, 0, "push and pull")],
            },
            &ctx,
        );
        assert!(matches!(
            merged.as_slice(),
            [PluginOutput::SetDiagnostics { diagnostics, .. }] if diagnostics.len() == 2
        ));
        let cleared = plugin.clear_instance_diagnostics(&key);
        assert!(matches!(
            cleared.as_slice(),
            [PluginOutput::ClearDiagnostics { .. }]
        ));
        assert!(plugin.diagnostics_by_instance.is_empty());
        assert!(plugin.pull_diagnostics_by_instance.is_empty());
    }

    #[test]
    fn document_colors_merge_servers_deterministically_and_reject_stale_results() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.css");
        fs::write(&path, ".a { color: #f00; background: #00f; }\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document(uri.clone(), generation);
        let color = |start, red, blue| crate::core::lsp_types::LspDocumentColor {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: start,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: start + 4,
                },
            },
            red,
            green: 0,
            blue,
            alpha: 255,
        };
        let red = color(12, 255, 0);
        let blue = color(30, 0, 255);
        let first = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().into(),
        };
        let second = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().into(),
        };
        plugin.document_color_requests.insert(
            (uri, generation),
            PendingDocumentColors {
                pending: HashSet::from([first.clone(), second.clone()]),
                context: context.clone(),
                ..PendingDocumentColors::default()
            },
        );
        let event = |colors| LspClientEvent::DocumentColorsResult {
            request_id: 1,
            context: context.clone(),
            colors,
        };
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&first, event(vec![blue, red]), &ctx)
                .is_empty()
        );
        let output = plugin.handle_instance_event(&second, event(vec![red]), &ctx);
        assert!(matches!(
            output.as_slice(),
            [PluginOutput::SetLspDocumentColors { colors, .. }]
                if colors == &vec![red, blue]
        ));

        editor.active_buffer_mut().insert_char('x');
        let stale_ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(&first, event(vec![red]), &stale_ctx)
                .is_empty()
        );
    }

    #[test]
    fn document_colors_publish_returned_provider_when_other_provider_errors() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.css");
        fs::write(&path, ".a { color: #f00; }\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let config = config_without_lsp_servers();
        let mut plugin = LspPlugin::new(&config, temp.path());
        let uri = path_to_file_uri(&path).unwrap();
        let generation = editor.active_buffer().version;
        let context = LspRequestContext::document(uri.clone(), generation);
        let first = ServerInstanceKey {
            definition_index: 0,
            root: temp.path().to_path_buf(),
        };
        let second = ServerInstanceKey {
            definition_index: 1,
            root: temp.path().to_path_buf(),
        };
        let color = crate::core::lsp_types::LspDocumentColor {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 12,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 16,
                },
            },
            red: 255,
            green: 0,
            blue: 0,
            alpha: 255,
        };
        let request_key = (uri, generation);
        plugin.document_color_requests.insert(
            request_key.clone(),
            PendingDocumentColors {
                pending: HashSet::from([first.clone(), second.clone()]),
                context: context.clone(),
                colors: Vec::new(),
            },
        );
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        assert!(
            plugin
                .handle_instance_event(
                    &first,
                    LspClientEvent::DocumentColorsResult {
                        request_id: 1,
                        context,
                        colors: vec![color],
                    },
                    &ctx,
                )
                .is_empty()
        );

        let output = plugin.handle_instance_event(
            &second,
            LspClientEvent::Error("provider crashed".to_string()),
            &ctx,
        );
        assert!(output.iter().any(|output| matches!(
            output,
            PluginOutput::SetLspDocumentColors { colors, .. } if colors == &vec![color]
        )));
        assert!(!plugin.document_color_requests.contains_key(&request_key));
    }

    #[test]
    fn document_links_resolve_on_selection_and_reject_unsafe_schemes() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const docs = 'link';\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "links-ls", &["typescript"])];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings[&doc_id].clone();
        let key = binding.instances[0].clone();
        let (handle, commands) = LspClientHandle::test_channel();
        plugin.instances.insert(
            key.clone(),
            LspServerRuntime {
                handle: Some(handle),
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    document_link: true,
                    document_link_resolve: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        let context = LspRequestContext::document(binding.uri, editor.active_buffer().version);
        let unresolved = crate::core::lsp_types::LspDocumentLink {
            range: crate::core::lsp_types::LspRange {
                start: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 14,
                },
                end: crate::core::lsp_types::LspPosition {
                    line: 0,
                    character_utf16: 18,
                },
            },
            target: None,
            tooltip: Some("Documentation".to_string()),
            raw: serde_json::json!({ "data": { "id": 1 } }),
        };
        let selection = LspDocumentLinkSelection {
            server: key.public_id(),
            context: context.clone(),
            link: unresolved.clone(),
        };
        assert!(plugin.select_document_link(&selection, &ctx).is_empty());
        assert!(matches!(
            commands.try_recv(),
            Ok(LspClientCommand::RequestDocumentLinkResolve { context: sent, .. })
                if sent == context
        ));

        let resolved = crate::core::lsp_types::LspDocumentLink {
            target: Some("https://example.com/docs".to_string()),
            ..unresolved.clone()
        };
        let opened = plugin.handle_instance_event(
            &key,
            LspClientEvent::DocumentLinkResolveResult {
                request_id: 2,
                context: context.clone(),
                link: Box::new(resolved),
            },
            &ctx,
        );
        assert!(matches!(
            opened.as_slice(),
            [PluginOutput::OpenUrl(target)] if target == "https://example.com/docs"
        ));

        let unsafe_selection = LspDocumentLinkSelection {
            server: key.public_id(),
            context,
            link: crate::core::lsp_types::LspDocumentLink {
                target: Some("file:///etc/passwd".to_string()),
                ..unresolved
            },
        };
        assert!(matches!(
            plugin.select_document_link(&unsafe_selection, &ctx).as_slice(),
            [PluginOutput::Message(message)] if message.contains("Refused")
        ));
    }

    #[test]
    fn queued_document_links_retry_the_next_ordered_capable_server() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "value").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![
            executable_server(temp.path(), "first-ls", &["typescript"]),
            executable_server(temp.path(), "second-ls", &["typescript"]),
        ];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let binding = plugin.doc_bindings[&doc_id].clone();
        let first = binding.instances[0].clone();
        let second = binding.instances[1].clone();
        let (handle, commands) = LspClientHandle::test_channel();
        plugin.instances.insert(
            first.clone(),
            LspServerRuntime {
                handle: None,
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary::default()),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        plugin.instances.insert(
            second,
            LspServerRuntime {
                handle: Some(handle),
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    document_link: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );
        let context = LspRequestContext::document(binding.uri, editor.active_buffer().version);
        let output = plugin.handle_instance_event(
            &first,
            LspClientEvent::RequestFailed {
                request_id: 1,
                context: context.clone(),
                method: "textDocument/documentLink".to_string(),
                message: "unsupported".to_string(),
                completion_candidate_id: None,
                locally_unsupported: true,
            },
            &ctx,
        );
        assert!(output.is_empty());
        assert!(matches!(
            commands.try_recv(),
            Ok(LspClientCommand::RequestDocumentLinks { generation, .. })
                if generation == context.generation
        ));
    }

    #[test]
    fn diagnostic_refresh_schedules_a_current_document_pull() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = 1;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = config_without_lsp_servers();
        config.lsp.servers = vec![executable_server(temp.path(), "pull-ls", &["typescript"])];
        let mut plugin = LspPlugin::new(&config, temp.path());
        let ctx = PluginContext::new(&editor, temp.path(), &config);
        let doc_id = editor.active_buffer().id;
        plugin.rebind_document(doc_id, &ctx);
        let key = plugin.doc_bindings[&doc_id].instances[0].clone();
        let (handle, commands) = LspClientHandle::test_channel();
        plugin.instances.insert(
            key.clone(),
            LspServerRuntime {
                handle: Some(handle),
                state: RuntimeState::Running,
                capabilities: Some(LspServerCapabilitySummary {
                    pull_diagnostics: true,
                    ..LspServerCapabilitySummary::default()
                }),
                retry_after: None,
                expecting_restart_stop: false,
            },
        );

        assert!(
            plugin
                .handle_instance_event(&key, LspClientEvent::DiagnosticRefreshRequested, &ctx)
                .is_empty()
        );
        assert!(plugin.pending_pull_diagnostics.contains_key(&doc_id));
        plugin.dispatch_due_requests(&ctx);
        assert!(commands.try_iter().any(|command| matches!(
            command,
            LspClientCommand::RequestDocumentDiagnostics { generation, .. }
                if generation == editor.active_buffer().version
        )));
    }
}
