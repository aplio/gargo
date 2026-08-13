use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

impl LspSeverity {
    pub fn from_lsp_code(code: Option<u64>) -> Self {
        match code {
            Some(1) => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Info,
            Some(4) => Self::Hint,
            _ => Self::Warning,
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Error => 4,
            Self::Warning => 3,
            Self::Info => 2,
            Self::Hint => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Hint => "hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LspDiagnosticCode {
    String(String),
    Number(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspDiagnosticTag {
    Unnecessary,
    Deprecated,
    Other(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnosticRelatedInformation {
    pub uri: String,
    pub range: LspRange,
    pub message: String,
}

/// A complete push diagnostic as received from an LSP server.
///
/// `server_id` is populated by the plugin layer, where the originating server
/// instance is known. `data` is retained for later code-action requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub range: LspRange,
    pub message: String,
    pub severity: LspSeverity,
    pub code: Option<LspDiagnosticCode>,
    pub code_description_href: Option<String>,
    pub source: Option<String>,
    pub tags: Vec<LspDiagnosticTag>,
    pub related_information: Vec<LspDiagnosticRelatedInformation>,
    pub data: Option<Value>,
    pub server_id: Option<String>,
}

impl LspDiagnostic {
    pub fn display_message(&self) -> String {
        let code = self.code.as_ref().map(|code| match code {
            LspDiagnosticCode::String(code) => code.clone(),
            LspDiagnosticCode::Number(code) => code.to_string(),
        });
        let origin = match (
            self.server_id.as_deref(),
            self.source.as_deref(),
            code.as_deref(),
        ) {
            (Some(server), Some(source), Some(code)) if !source.is_empty() => {
                format!("{server}/{source}[{code}]")
            }
            (Some(server), Some(source), _) if !source.is_empty() => {
                format!("{server}/{source}")
            }
            (Some(server), _, Some(code)) => format!("{server}[{code}]"),
            (Some(server), _, _) => server.to_string(),
            (None, Some(source), Some(code)) if !source.is_empty() => {
                format!("{source}[{code}]")
            }
            (None, Some(source), _) if !source.is_empty() => source.to_string(),
            (None, _, Some(code)) => code.to_string(),
            _ => String::new(),
        };
        let mut message = format!("{}: ", self.severity.label());
        if !origin.is_empty() {
            message.push_str(&origin);
            message.push_str(": ");
        }
        message.push_str(&self.message.replace(['\r', '\n'], " "));
        if self.tags.contains(&LspDiagnosticTag::Unnecessary) {
            message.push_str(" [unnecessary]");
        }
        if self.tags.contains(&LspDiagnosticTag::Deprecated) {
            message.push_str(" [deprecated]");
        }
        if !self.related_information.is_empty() {
            message.push_str(&format!(" (+{} related)", self.related_information.len()));
        }
        message
    }
}

#[derive(Debug, Clone)]
pub struct LspLocation {
    pub uri: String,
    pub line: usize,
    pub character_utf16: usize,
}

/// A normalized document/workspace symbol. Hierarchical `DocumentSymbol`
/// responses are flattened in pre-order while retaining `depth`; legacy flat
/// `SymbolInformation` responses use `depth == 0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSymbol {
    pub name: String,
    pub detail: Option<String>,
    pub kind: Option<u32>,
    pub uri: String,
    pub range: LspRange,
    pub selection_range: LspRange,
    pub container_name: Option<String>,
    pub depth: usize,
}

/// The renderable subset of an LSP inlay hint. Label parts are joined without
/// losing their visible text; resolve-only metadata stays out of the UI until
/// `inlayHint/resolve` is implemented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspInlayHint {
    pub position: LspPosition,
    pub label: String,
    pub kind: Option<u32>,
    pub tooltip: Option<String>,
    pub padding_left: bool,
    pub padding_right: bool,
}

/// A symbol occurrence returned by `textDocument/documentHighlight`.
/// Servers may distinguish plain text occurrences from read and write access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LspDocumentHighlightKind {
    #[default]
    Text,
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LspDocumentHighlight {
    pub range: LspRange,
    pub kind: LspDocumentHighlightKind,
}

/// A clamped sRGB color returned by `textDocument/documentColor`. Components
/// are bytes because terminal rendering cannot preserve protocol float precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspDocumentColor {
    pub range: LspRange,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDocumentLink {
    pub range: LspRange,
    pub target: Option<String>,
    pub tooltip: Option<String>,
    /// Preserves server-specific data for `documentLink/resolve`.
    pub raw: Value,
}

/// Metadata attached to an asynchronous LSP request.  The generation is owned
/// by the caller and can be used to discard a response after the document or
/// UI state that originated the request has changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspRequestContext {
    pub uri: Option<String>,
    pub generation: u64,
    /// Editor-local correlation token for workflows that can issue otherwise
    /// identical requests concurrently. It is never sent on the LSP wire.
    pub request_token: Option<u64>,
    /// Position that originated a cursor-sensitive request. Position-less
    /// requests such as completionItem/resolve leave both fields unset.
    pub line: Option<u32>,
    pub character_utf16: Option<u32>,
    /// Selection range that originated a range-sensitive request.
    pub range: Option<LspRange>,
}

impl LspRequestContext {
    pub fn document(uri: impl Into<String>, generation: u64) -> Self {
        Self {
            uri: Some(uri.into()),
            generation,
            request_token: None,
            line: None,
            character_utf16: None,
            range: None,
        }
    }

    pub fn document_position(
        uri: impl Into<String>,
        generation: u64,
        line: u32,
        character_utf16: u32,
    ) -> Self {
        Self {
            uri: Some(uri.into()),
            generation,
            request_token: None,
            line: Some(line),
            character_utf16: Some(character_utf16),
            range: None,
        }
    }

    pub fn document_range(uri: impl Into<String>, generation: u64, range: LspRange) -> Self {
        Self {
            uri: Some(uri.into()),
            generation,
            request_token: None,
            line: None,
            character_utf16: None,
            range: Some(range),
        }
    }
}

/// Immutable editor state associated with a displayed completion list.
///
/// Unlike a request context, every field is required: accepting a completion
/// after any of these values changes could apply its text edits to the wrong
/// document or range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionContext {
    pub uri: String,
    pub generation: u64,
    pub line: u32,
    pub character_utf16: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LspTextDocumentSyncKind {
    None,
    Full,
    Incremental,
    #[default]
    Unknown,
}

/// The subset of the initialize result that the editor needs for feature
/// gating and protocol decisions.  The raw initialize result deliberately
/// stays inside the protocol worker; this value is cheap to clone and pass to
/// the UI/plugin layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspServerCapabilitySummary {
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub position_encoding: Option<String>,
    pub text_document_sync: LspTextDocumentSyncKind,
    pub open_close: bool,
    pub save: bool,
    pub save_include_text: bool,
    pub completion: bool,
    pub completion_resolve: bool,
    pub completion_trigger_characters: Vec<String>,
    pub hover: bool,
    pub signature_help: bool,
    pub signature_help_trigger_characters: Vec<String>,
    pub declaration: bool,
    pub definition: bool,
    pub type_definition: bool,
    pub implementation: bool,
    pub references: bool,
    pub document_highlight: bool,
    pub document_color: bool,
    pub document_link: bool,
    pub document_link_resolve: bool,
    pub document_symbols: bool,
    pub workspace_symbols: bool,
    pub workspace_symbol_resolve: bool,
    pub code_actions: bool,
    pub code_action_resolve: bool,
    pub rename: bool,
    pub prepare_rename: bool,
    pub document_formatting: bool,
    pub range_formatting: bool,
    pub on_type_formatting: bool,
    pub inlay_hints: bool,
    pub inlay_hint_resolve: bool,
    /// The server advertises the LSP 3.17 diagnostic provider. This is kept
    /// separate from push diagnostics, which have no server capability bit.
    pub pull_diagnostics: bool,
    /// Optional identifier that must be echoed in pull-diagnostic requests.
    pub diagnostic_identifier: Option<String>,
    pub workspace_diagnostics: bool,
    pub semantic_tokens: bool,
    pub semantic_token_types: Vec<String>,
    pub semantic_token_modifiers: Vec<String>,
    pub execute_command: bool,
    pub execute_commands: Vec<String>,
    pub workspace_folders: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspPosition {
    pub line: usize,
    pub character_utf16: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

/// A text document target from `WorkspaceEdit.documentChanges`.
///
/// `version: None` corresponds to JSON `null` (or the unversioned `changes`
/// form). A present version lets the application reject an edit prepared for
/// stale document contents before mutating any buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspVersionedTextDocumentIdentifier {
    pub uri: String,
    pub version: Option<i64>,
    /// Editor generation that was known to correspond to `version` when the
    /// response was received. Protocol parsing always leaves this unset; the
    /// owning LSP runtime may stamp it only after matching its wire-version
    /// ledger. The edit applicator then revalidates it immediately before any
    /// buffer is mutated.
    pub editor_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextDocumentEdit {
    pub text_document: LspVersionedTextDocumentIdentifier,
    pub edits: Vec<LspTextEdit>,
}

/// Resource operations are parsed so they can be rejected explicitly by the
/// safe edit applicator. Gargo does not create, rename, or delete files in
/// response to an LSP workspace edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspDocumentChange {
    TextDocumentEdit(LspTextDocumentEdit),
    CreateFile { uri: String },
    RenameFile { old_uri: String, new_uri: String },
    DeleteFile { uri: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspWorkspaceEdit {
    pub document_changes: Vec<LspDocumentChange>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspCommand {
    pub title: String,
    pub command: String,
    pub arguments: Vec<Value>,
}

/// Why an LSP command is being executed. A command returned by a code action
/// inherits that feature's routing policy; a directly exposed command remains
/// governed by the separate workspace-command policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspCommandOrigin {
    CodeAction,
    Workspace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspCodeAction {
    pub title: String,
    pub kind: Option<String>,
    pub is_preferred: bool,
    pub disabled_reason: Option<String>,
    pub edit: Option<LspWorkspaceEdit>,
    pub command: Option<LspCommand>,
    pub data: Option<Value>,
    /// Retained for codeAction/resolve so server-specific fields round-trip.
    pub raw: Value,
}

/// Stable public identifier for a private LSP runtime. UI actions carry this
/// value back to the plugin so resolve/rename/executeCommand is always routed
/// to the server that produced the candidate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LspServerInstanceId {
    pub definition_index: usize,
    pub root: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCodeActionSelection {
    pub server: LspServerInstanceId,
    pub context: LspRequestContext,
    pub action: LspCodeAction,
}

/// A document link paired with the runtime that produced it. Keeping the
/// source server is required because unresolved links must be sent back to
/// that exact server for `documentLink/resolve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDocumentLinkSelection {
    pub server: LspServerInstanceId,
    pub context: LspRequestContext,
    pub link: LspDocumentLink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspRenamePrompt {
    pub server: LspServerInstanceId,
    pub context: LspRequestContext,
    pub range: Option<LspRange>,
    pub placeholder: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspCompletionItem {
    /// Editor-local identity used to correlate an asynchronous resolve response
    /// with the candidate that was selected. This is never sent on the wire.
    pub candidate_id: u64,
    /// Runtime that produced this item. Resolve must be routed back to it when
    /// multiple language servers contribute to one completion popup.
    pub source_server: Option<LspServerInstanceId>,
    /// Whether the producing server advertised completionItem/resolve.
    pub resolve_available: bool,
    /// True after this exact candidate has passed through completionItem/resolve.
    pub resolved: bool,
    pub label: String,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub sort_text: Option<String>,
    pub filter_text: Option<String>,
    pub insert_text: Option<String>,
    pub text_edit: Option<LspTextEdit>,
    /// Present for an InsertReplaceEdit. `text_edit.range` is the replace
    /// range, while this is the narrower range used while inserting.
    pub insert_range: Option<LspRange>,
    pub kind: Option<u32>,
    pub insert_text_format: Option<u32>,
    pub additional_text_edits: Vec<LspTextEdit>,
    pub data: Option<Value>,
    /// Retained so completionItem/resolve can round-trip server-specific fields
    /// that the editor does not otherwise interpret.
    pub raw: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspCompletionResult {
    pub is_incomplete: bool,
    pub items: Vec<LspCompletionItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspParameterLabel {
    Simple(String),
    LabelOffsets { start: u32, end: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspParameterInformation {
    pub label: LspParameterLabel,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSignatureInformation {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<LspParameterInformation>,
    pub active_parameter: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspSignatureHelp {
    pub signatures: Vec<LspSignatureInformation>,
    pub active_signature: Option<u32>,
    pub active_parameter: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspProgressToken {
    String(String),
    Number(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspMessageType {
    Error,
    Warning,
    Info,
    Log,
    Debug,
    Unknown(u64),
}

impl LspMessageType {
    pub fn from_lsp_code(code: Option<u64>) -> Option<Self> {
        code.map(|code| match code {
            1 => Self::Error,
            2 => Self::Warning,
            3 => Self::Info,
            4 => Self::Log,
            5 => Self::Debug,
            other => Self::Unknown(other),
        })
    }
}
