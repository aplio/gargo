use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::core::document::{Document, DocumentId};
use crate::core::editor::Editor;
use crate::core::lsp_types::{
    LspCodeActionSelection, LspCommand, LspCommandOrigin, LspCompletionContext, LspCompletionItem,
    LspDiagnostic, LspDocumentColor, LspDocumentHighlight, LspDocumentLinkSelection, LspInlayHint,
    LspRenamePrompt, LspRequestContext, LspServerInstanceId, LspSignatureHelp, LspWorkspaceEdit,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandSpec {
    pub id: String,
    pub label: String,
    pub category: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspPickerLocation {
    pub path: PathBuf,
    pub line: usize,
    pub character_utf16: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSymbolPickerEntry {
    pub label: String,
    pub path: PathBuf,
    pub line: usize,
    pub character_utf16: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnosticPickerEntry {
    pub path: PathBuf,
    pub line: usize,
    pub character_utf16: usize,
    pub label: String,
    pub detail_lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum PluginOutput {
    Message(String),
    OpenUrl(String),
    OpenFileAtLsp {
        path: PathBuf,
        line: usize,
        character_utf16: usize,
    },
    OpenLspReferencesPicker {
        caller_label: String,
        locations: Vec<LspPickerLocation>,
    },
    OpenLspSymbolPicker {
        caller_label: String,
        entries: Vec<LspSymbolPickerEntry>,
    },
    OpenLspDiagnosticsPicker {
        caller_label: String,
        diagnostics: Vec<LspDiagnosticPickerEntry>,
    },
    SetDiagnostics {
        path: PathBuf,
        version: Option<i64>,
        diagnostics: Vec<LspDiagnostic>,
    },
    ClearDiagnostics {
        path: PathBuf,
    },
    /// Replace the active insert-mode completion popup. The document URI and
    /// generation let the app reject a response that arrived after editing or
    /// switching buffers.
    ShowLspCompletions {
        context: LspCompletionContext,
        items: Vec<LspCompletionItem>,
    },
    /// Apply only after completionItem/resolve has returned for the exact
    /// candidate and request context chosen by the user.
    ApplyResolvedLspCompletion {
        context: LspCompletionContext,
        item: Box<LspCompletionItem>,
    },
    CloseLspCompletion,
    /// Show hover documentation for the active document. As with completion,
    /// the app validates the URI and generation before opening the popup.
    ShowLspHover {
        uri: String,
        generation: u64,
        contents: String,
    },
    ShowLspSignatureHelp {
        uri: String,
        generation: u64,
        signature_help: LspSignatureHelp,
    },
    SetLspInlayHints {
        uri: String,
        generation: u64,
        hints: Vec<LspInlayHint>,
    },
    ClearLspInlayHints {
        uri: String,
    },
    SetLspDocumentHighlights {
        context: LspRequestContext,
        highlights: Vec<LspDocumentHighlight>,
    },
    ClearLspDocumentHighlights {
        uri: String,
    },
    SetLspDocumentColors {
        uri: String,
        generation: u64,
        colors: Vec<LspDocumentColor>,
    },
    ClearLspDocumentColors {
        uri: String,
    },
    ApplyLspWorkspaceEdit {
        edit: LspWorkspaceEdit,
        label: String,
    },
    /// Complete an intercepted save. `edit == None` means formatting failed
    /// or was unavailable; the app still performs the explicit user save.
    FinishLspFormatBeforeSave {
        context: LspRequestContext,
        edit: Option<LspWorkspaceEdit>,
        error: Option<String>,
    },
    PromptLspRename(LspRenamePrompt),
    ShowLspCodeActions(Vec<LspCodeActionSelection>),
    ApplyLspCodeAction(LspCodeActionSelection),
    ShowLspDocumentLinks(Vec<LspDocumentLinkSelection>),
    /// goto_definition was requested but no LSP server is available for the
    /// active document; the app falls back to the tree-sitter symbol index.
    LspGotoDefinitionUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginEvent {
    Tick,
    BufferActivated {
        doc_id: DocumentId,
    },
    BufferChanged {
        doc_id: DocumentId,
    },
    BufferSaved {
        doc_id: DocumentId,
    },
    /// Request document formatting before the matching buffer is written.
    /// The URI/generation pair is the correlation key for async completion.
    LspFormatBeforeSaveRequested {
        doc_id: DocumentId,
        context: LspRequestContext,
    },
    /// The file backing an existing document changed (including the first
    /// Save As of a scratch buffer).  LSP clients must close the old URI,
    /// re-run language/root routing, and open the new URI before sending save.
    BufferPathChanged {
        doc_id: DocumentId,
        old_path: Option<PathBuf>,
    },
    BufferClosed {
        doc_id: DocumentId,
        path: Option<PathBuf>,
    },
    LspRenameSubmitted {
        prompt: LspRenamePrompt,
        new_name: String,
    },
    LspCodeActionSelected(LspCodeActionSelection),
    LspDocumentLinkSelected(LspDocumentLinkSelection),
    LspCompletionResolveRequested {
        context: LspCompletionContext,
        item: Box<LspCompletionItem>,
        accept_after_resolve: bool,
    },
    /// The user explicitly dismissed or accepted this completion session.
    /// Automatic close/reopen while typing is not a dismissal.
    LspCompletionClosed {
        context: LspCompletionContext,
    },
    LspExecuteCommand {
        server: LspServerInstanceId,
        context: LspRequestContext,
        command: LspCommand,
        origin: LspCommandOrigin,
    },
}

pub struct PluginContext<'a> {
    editor: &'a Editor,
    project_root: &'a Path,
    config: &'a Config,
}

impl<'a> PluginContext<'a> {
    pub fn new(editor: &'a Editor, project_root: &'a Path, config: &'a Config) -> Self {
        Self {
            editor,
            project_root,
            config,
        }
    }

    pub fn editor(&self) -> &Editor {
        self.editor
    }

    pub fn project_root(&self) -> &Path {
        self.project_root
    }

    pub fn config(&self) -> &Config {
        self.config
    }

    pub fn document(&self, doc_id: DocumentId) -> Option<&Document> {
        self.editor.buffers().iter().find(|d| d.id == doc_id)
    }
}

pub trait Plugin: Send {
    fn id(&self) -> &str;
    fn commands(&self) -> &[PluginCommandSpec];
    /// Ids of commands that should be hidden from the command palette given the
    /// plugin's current runtime state. Registered commands stay runnable (so old
    /// keybindings keep working); they are merely filtered out of the picker.
    fn hidden_command_ids(&self) -> Vec<String> {
        Vec::new()
    }
    fn on_command(&mut self, command_id: &str, ctx: &PluginContext) -> Vec<PluginOutput>;
    fn on_event(&mut self, event: &PluginEvent, ctx: &PluginContext) -> Vec<PluginOutput>;
    fn poll(&mut self, ctx: &PluginContext) -> Vec<PluginOutput>;
}
