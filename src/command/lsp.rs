use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::command::registry::{CommandContext, CommandEffect, CommandEntry, CommandRegistry};
use crate::core::lsp_types::{
    LspCodeAction, LspCommand, LspCompletionContext, LspCompletionItem, LspCompletionResult,
    LspDiagnostic, LspDiagnosticCode, LspDiagnosticRelatedInformation, LspDiagnosticTag,
    LspDocumentChange, LspDocumentColor, LspDocumentHighlight, LspDocumentHighlightKind,
    LspDocumentLink, LspInlayHint, LspLocation, LspMessageType, LspParameterInformation,
    LspParameterLabel, LspPosition, LspProgressToken, LspRange, LspRequestContext,
    LspServerCapabilitySummary, LspSeverity, LspSignatureHelp, LspSignatureInformation, LspSymbol,
    LspTextDocumentEdit, LspTextDocumentSyncKind, LspTextEdit, LspVersionedTextDocumentIdentifier,
    LspWorkspaceEdit,
};
use crate::input::action::{Action, AppAction, IntegrationAction};

const SHUTDOWN_RESPONSE_TIMEOUT: Duration = Duration::from_millis(500);
const EXIT_PROCESS_TIMEOUT: Duration = Duration::from_millis(250);
const READER_JOIN_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub enum LspClientCommand {
    Start {
        project_root: PathBuf,
        command: String,
        args: Vec<String>,
        environment: HashMap<String, String>,
        initialization_options: Value,
        timeout_secs: u64,
    },
    Stop,
    SyncFull {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    DidSave {
        uri: String,
        text: String,
    },
    DidClose {
        uri: String,
    },
    RequestHover {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestDefinition {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestDeclaration {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestTypeDefinition {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestImplementation {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestReferences {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestCompletion {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
        /// LSP CompletionTriggerKind (1=invoked, 2=trigger character,
        /// 3=trigger for incomplete completions).
        trigger_kind: Option<u32>,
        trigger_character: Option<String>,
    },
    RequestCompletionResolve {
        item: Box<LspCompletionItem>,
        context: LspCompletionContext,
    },
    RequestSignatureHelp {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestDocumentFormatting {
        uri: String,
        generation: u64,
        request_token: Option<u64>,
        tab_size: u32,
        insert_spaces: bool,
    },
    RequestRangeFormatting {
        uri: String,
        range: LspRange,
        generation: u64,
        tab_size: u32,
        insert_spaces: bool,
    },
    RequestDocumentSymbols {
        uri: String,
        generation: u64,
    },
    RequestWorkspaceSymbols {
        query: String,
        context_uri: String,
        generation: u64,
    },
    RequestInlayHints {
        uri: String,
        range: LspRange,
        generation: u64,
    },
    RequestDocumentHighlights {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    /// Request the current diagnostics for one synchronized document. The
    /// worker supplies the last result id, when available, so servers may
    /// answer with an `unchanged` report.
    RequestDocumentDiagnostics {
        uri: String,
        generation: u64,
    },
    RequestDocumentColors {
        uri: String,
        generation: u64,
    },
    RequestDocumentLinks {
        uri: String,
        generation: u64,
    },
    RequestDocumentLinkResolve {
        link: Box<LspDocumentLink>,
        context: LspRequestContext,
    },
    RequestPrepareRename {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
    },
    RequestRename {
        uri: String,
        line: u32,
        character_utf16: u32,
        generation: u64,
        new_name: String,
    },
    RequestCodeActions {
        uri: String,
        range: LspRange,
        generation: u64,
        diagnostics: Vec<Value>,
    },
    RequestCodeActionResolve {
        action: Box<LspCodeAction>,
        context: LspRequestContext,
    },
    RequestExecuteCommand {
        command: LspCommand,
        context: LspRequestContext,
    },
}

#[derive(Debug, Clone)]
pub enum LspClientEvent {
    Started {
        capabilities: LspServerCapabilitySummary,
    },
    Stopped,
    PublishDiagnostics {
        uri: String,
        version: Option<i64>,
        diagnostics: Vec<LspDiagnostic>,
    },
    PullDiagnosticsResult {
        request_id: i64,
        context: LspRequestContext,
        result_id: Option<String>,
        unchanged: bool,
        diagnostics: Vec<LspDiagnostic>,
    },
    /// A server request asking the client to pull diagnostics again. The
    /// protocol response has already been sent when this event is emitted.
    DiagnosticRefreshRequested,
    HoverResult {
        request_id: i64,
        context: LspRequestContext,
        contents: String,
    },
    DefinitionResult {
        request_id: i64,
        context: LspRequestContext,
        locations: Vec<LspLocation>,
    },
    DeclarationResult {
        request_id: i64,
        context: LspRequestContext,
        locations: Vec<LspLocation>,
    },
    TypeDefinitionResult {
        request_id: i64,
        context: LspRequestContext,
        locations: Vec<LspLocation>,
    },
    ImplementationResult {
        request_id: i64,
        context: LspRequestContext,
        locations: Vec<LspLocation>,
    },
    ReferencesResult {
        request_id: i64,
        context: LspRequestContext,
        locations: Vec<LspLocation>,
    },
    CompletionResult {
        request_id: i64,
        context: LspRequestContext,
        completion: LspCompletionResult,
    },
    CompletionResolveResult {
        request_id: i64,
        context: LspRequestContext,
        candidate_id: u64,
        item: Box<LspCompletionItem>,
    },
    SignatureHelpResult {
        request_id: i64,
        context: LspRequestContext,
        signature_help: Option<LspSignatureHelp>,
    },
    DocumentFormattingResult {
        request_id: i64,
        context: LspRequestContext,
        edits: Vec<LspTextEdit>,
    },
    RangeFormattingResult {
        request_id: i64,
        context: LspRequestContext,
        edits: Vec<LspTextEdit>,
    },
    DocumentSymbolsResult {
        request_id: i64,
        context: LspRequestContext,
        symbols: Vec<LspSymbol>,
    },
    WorkspaceSymbolsResult {
        request_id: i64,
        context: LspRequestContext,
        symbols: Vec<LspSymbol>,
    },
    InlayHintsResult {
        request_id: i64,
        context: LspRequestContext,
        hints: Vec<LspInlayHint>,
    },
    DocumentHighlightsResult {
        request_id: i64,
        context: LspRequestContext,
        highlights: Vec<LspDocumentHighlight>,
    },
    DocumentColorsResult {
        request_id: i64,
        context: LspRequestContext,
        colors: Vec<LspDocumentColor>,
    },
    DocumentLinksResult {
        request_id: i64,
        context: LspRequestContext,
        links: Vec<LspDocumentLink>,
    },
    DocumentLinkResolveResult {
        request_id: i64,
        context: LspRequestContext,
        link: Box<LspDocumentLink>,
    },
    PrepareRenameResult {
        request_id: i64,
        context: LspRequestContext,
        valid: bool,
        range: Option<LspRange>,
        placeholder: Option<String>,
    },
    RenameResult {
        request_id: i64,
        context: LspRequestContext,
        edit: LspWorkspaceEdit,
    },
    CodeActionsResult {
        request_id: i64,
        context: LspRequestContext,
        actions: Vec<LspCodeAction>,
    },
    CodeActionResolveResult {
        request_id: i64,
        context: LspRequestContext,
        action: Box<LspCodeAction>,
    },
    ExecuteCommandResult {
        request_id: i64,
        context: LspRequestContext,
        edit: Option<LspWorkspaceEdit>,
    },
    RequestFailed {
        request_id: i64,
        context: LspRequestContext,
        method: String,
        message: String,
        /// Present for `completionItem/resolve`, whose failures must be
        /// correlated to one editor-local candidate rather than every resolve
        /// request at the same cursor position.
        completion_candidate_id: Option<u64>,
        /// True only when negotiated capabilities rejected the request before
        /// it was written to the language server.
        locally_unsupported: bool,
    },
    LogMessage {
        message_type: Option<LspMessageType>,
        message: String,
    },
    ShowMessage {
        message_type: Option<LspMessageType>,
        message: String,
    },
    Progress {
        token: LspProgressToken,
        value: Value,
    },
    Error(String),
}

pub struct LspClientHandle {
    pub command_tx: mpsc::Sender<LspClientCommand>,
    pub event_rx: mpsc::Receiver<LspClientEvent>,
    _worker_thread: Option<thread::JoinHandle<()>>,
}

impl LspClientHandle {
    pub fn new() -> Result<Self, String> {
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let worker = LspClientWorker::new(command_rx, event_tx);
        let worker_thread = thread::Builder::new()
            .name("lsp-client".to_string())
            .spawn(move || worker.run())
            .map_err(|e| format!("Failed to spawn LSP worker thread: {}", e))?;

        Ok(Self {
            command_tx,
            event_rx,
            _worker_thread: Some(worker_thread),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, mpsc::Receiver<LspClientCommand>) {
        let (command_tx, command_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        (
            Self {
                command_tx,
                event_rx,
                _worker_thread: None,
            },
            command_rx,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRequestKind {
    Initialize,
    Hover,
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    References,
    Completion,
    CompletionResolve,
    SignatureHelp,
    DocumentFormatting,
    RangeFormatting,
    DocumentSymbols,
    WorkspaceSymbols,
    InlayHints,
    DocumentHighlights,
    DocumentDiagnostics,
    DocumentColors,
    DocumentLinks,
    DocumentLinkResolve,
    PrepareRename,
    Rename,
    CodeActions,
    CodeActionResolve,
    ExecuteCommand,
}

impl PendingRequestKind {
    fn method(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Hover => "textDocument/hover",
            Self::Definition => "textDocument/definition",
            Self::Declaration => "textDocument/declaration",
            Self::TypeDefinition => "textDocument/typeDefinition",
            Self::Implementation => "textDocument/implementation",
            Self::References => "textDocument/references",
            Self::Completion => "textDocument/completion",
            Self::CompletionResolve => "completionItem/resolve",
            Self::SignatureHelp => "textDocument/signatureHelp",
            Self::DocumentFormatting => "textDocument/formatting",
            Self::RangeFormatting => "textDocument/rangeFormatting",
            Self::DocumentSymbols => "textDocument/documentSymbol",
            Self::WorkspaceSymbols => "workspace/symbol",
            Self::InlayHints => "textDocument/inlayHint",
            Self::DocumentHighlights => "textDocument/documentHighlight",
            Self::DocumentDiagnostics => "textDocument/diagnostic",
            Self::DocumentColors => "textDocument/documentColor",
            Self::DocumentLinks => "textDocument/documentLink",
            Self::DocumentLinkResolve => "documentLink/resolve",
            Self::PrepareRename => "textDocument/prepareRename",
            Self::Rename => "textDocument/rename",
            Self::CodeActions => "textDocument/codeAction",
            Self::CodeActionResolve => "codeAction/resolve",
            Self::ExecuteCommand => "workspace/executeCommand",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRequest {
    kind: PendingRequestKind,
    context: LspRequestContext,
    completion_candidate_id: Option<u64>,
    deadline: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenDocument {
    version: i32,
    text: String,
}

struct LspClientWorker {
    command_rx: mpsc::Receiver<LspClientCommand>,
    event_tx: mpsc::Sender<LspClientEvent>,
    child: Option<Child>,
    stdin: Option<Box<dyn Write + Send>>,
    incoming_rx: Option<mpsc::Receiver<Value>>,
    reader_thread: Option<thread::JoinHandle<()>>,
    pending: HashMap<i64, PendingRequest>,
    open_docs: HashMap<String, OpenDocument>,
    document_diagnostic_result_ids: HashMap<String, String>,
    document_diagnostic_latest_requests: HashMap<String, i64>,
    queued_until_initialized: Vec<LspClientCommand>,
    next_request_id: i64,
    initialized: bool,
    server_capabilities: Option<LspServerCapabilitySummary>,
    workspace_folders: Vec<(String, String)>,
    initialization_options: Value,
    request_timeout: Duration,
}

impl LspClientWorker {
    fn new(
        command_rx: mpsc::Receiver<LspClientCommand>,
        event_tx: mpsc::Sender<LspClientEvent>,
    ) -> Self {
        Self {
            command_rx,
            event_tx,
            child: None,
            stdin: None,
            incoming_rx: None,
            reader_thread: None,
            pending: HashMap::new(),
            open_docs: HashMap::new(),
            document_diagnostic_result_ids: HashMap::new(),
            document_diagnostic_latest_requests: HashMap::new(),
            queued_until_initialized: Vec::new(),
            next_request_id: 1,
            initialized: false,
            server_capabilities: None,
            workspace_folders: Vec::new(),
            initialization_options: Value::Null,
            request_timeout: Duration::from_secs(20),
        }
    }

    fn run(mut self) {
        loop {
            self.drain_incoming_messages();
            self.check_process_exit();
            self.expire_pending_requests();

            match self.command_rx.recv_timeout(Duration::from_millis(16)) {
                Ok(cmd) => self.handle_command(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.stop_process();
                    break;
                }
            }
        }
    }

    fn check_process_exit(&mut self) {
        let exit = match self.child.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Some(Ok(status)),
            Some(Err(error)) => Some(Err(error)),
            Some(Ok(None)) | None => None,
        };
        let Some(exit) = exit else {
            return;
        };

        let message = match exit {
            Ok(status) => format!("LSP process exited unexpectedly ({status})"),
            Err(error) => format!("Failed to query LSP process status: {error}"),
        };
        let _ = self.event_tx.send(LspClientEvent::Error(message));
        self.terminate_process(false);
    }

    fn expire_pending_requests(&mut self) {
        let now = Instant::now();
        let expired_ids: Vec<i64> = self
            .pending
            .iter()
            .filter_map(|(request_id, pending)| (pending.deadline <= now).then_some(*request_id))
            .collect();

        for request_id in expired_ids {
            let Some(pending) = self.pending.remove(&request_id) else {
                continue;
            };
            let method = pending.kind.method();
            if pending.kind == PendingRequestKind::Initialize {
                let _ = self.event_tx.send(LspClientEvent::Error(format!(
                    "LSP initialize request timed out after {}s",
                    self.request_timeout.as_secs()
                )));
                self.queued_until_initialized.clear();
                self.terminate_process(false);
                break;
            }
            let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                request_id,
                context: pending.context,
                method: method.to_string(),
                message: format!(
                    "LSP request {method} timed out after {}s",
                    self.request_timeout.as_secs()
                ),
                completion_candidate_id: pending.completion_candidate_id,
                locally_unsupported: false,
            });
        }
    }

    fn handle_command(&mut self, command: LspClientCommand) {
        match command {
            LspClientCommand::Start {
                project_root,
                command,
                args,
                environment,
                initialization_options,
                timeout_secs,
            } => {
                self.start_process(
                    &project_root,
                    &command,
                    &args,
                    &environment,
                    initialization_options,
                    timeout_secs,
                );
            }
            LspClientCommand::Stop => self.stop_process(),
            other => {
                if self.stdin.is_none() {
                    let _ = self.event_tx.send(LspClientEvent::Error(
                        "LSP process is not running".to_string(),
                    ));
                    return;
                }
                if !self.initialized {
                    self.queued_until_initialized.push(other);
                    return;
                }
                self.handle_initialized_command(other);
            }
        }
    }

    fn handle_initialized_command(&mut self, command: LspClientCommand) {
        match command {
            LspClientCommand::SyncFull {
                uri,
                language_id,
                version,
                text,
            } => {
                let previous = self.open_docs.get(&uri).cloned();
                if previous
                    .as_ref()
                    .is_some_and(|document| version <= document.version)
                {
                    return;
                }
                let capabilities = self.server_capabilities.clone().unwrap_or_default();

                if previous.is_none() && capabilities.open_close {
                    self.send_notification(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": uri.clone(),
                                "languageId": language_id.clone(),
                                "version": version,
                                "text": text.clone(),
                            }
                        }),
                    );
                } else {
                    let content_change = match capabilities.text_document_sync {
                        LspTextDocumentSyncKind::Full => previous
                            .as_ref()
                            .filter(|document| document.text != text)
                            .map(|_| json!({ "text": text }))
                            .or_else(|| previous.is_none().then(|| json!({ "text": text }))),
                        LspTextDocumentSyncKind::Incremental => previous
                            .as_ref()
                            .and_then(|document| incremental_content_change(&document.text, &text))
                            .or_else(|| previous.is_none().then(|| json!({ "text": text }))),
                        LspTextDocumentSyncKind::None | LspTextDocumentSyncKind::Unknown => None,
                    };
                    if let Some(content_change) = content_change {
                        self.send_notification(
                            "textDocument/didChange",
                            json!({
                                "textDocument": { "uri": uri.clone(), "version": version },
                                "contentChanges": [content_change],
                            }),
                        );
                    }
                }

                self.open_docs.insert(uri, OpenDocument { version, text });
            }
            LspClientCommand::DidSave { uri, text } => {
                let capabilities = self.server_capabilities.clone().unwrap_or_default();
                if self.open_docs.contains_key(&uri) && capabilities.save {
                    let mut params = json!({
                        "textDocument": { "uri": uri.clone() },
                    });
                    if capabilities.save_include_text {
                        params["text"] = Value::String(text.clone());
                    }
                    self.send_notification("textDocument/didSave", params);
                }
                if let Some(document) = self.open_docs.get_mut(&uri) {
                    document.text = text;
                }
            }
            LspClientCommand::DidClose { uri } => {
                let was_open = self.open_docs.remove(&uri).is_some();
                self.document_diagnostic_result_ids.remove(&uri);
                self.document_diagnostic_latest_requests.remove(&uri);
                let open_close = self
                    .server_capabilities
                    .as_ref()
                    .is_some_and(|capabilities| capabilities.open_close);
                if was_open && open_close {
                    self.send_notification(
                        "textDocument/didClose",
                        json!({
                            "textDocument": { "uri": uri }
                        }),
                    );
                }
            }
            LspClientCommand::RequestHover {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Hover, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/hover",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestDefinition {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Definition, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/definition",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestDeclaration {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Declaration, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/declaration",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestTypeDefinition {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::TypeDefinition, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/typeDefinition",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestImplementation {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Implementation, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/implementation",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestReferences {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::References, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/references",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                        "context": { "includeDeclaration": true },
                    }),
                );
            }
            LspClientCommand::RequestCompletion {
                uri,
                line,
                character_utf16,
                generation,
                trigger_kind,
                trigger_character,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Completion, context)
                else {
                    return;
                };
                let mut params = json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character_utf16 },
                });
                if let Some(trigger_kind) = trigger_kind {
                    params["context"] = json!({
                        "triggerKind": trigger_kind,
                        "triggerCharacter": trigger_character,
                    });
                }
                self.send_request(request_id, "textDocument/completion", params);
            }
            LspClientCommand::RequestCompletionResolve { item, context } => {
                let candidate_id = item.candidate_id;
                let request_context = LspRequestContext::document_position(
                    context.uri,
                    context.generation,
                    context.line,
                    context.character_utf16,
                );
                let Some(request_id) = self.begin_supported_request_with_candidate(
                    PendingRequestKind::CompletionResolve,
                    request_context,
                    Some(candidate_id),
                ) else {
                    return;
                };
                let params = completion_item_to_value(&item);
                self.send_request(request_id, "completionItem/resolve", params);
            }
            LspClientCommand::RequestSignatureHelp {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::SignatureHelp, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/signatureHelp",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestDocumentFormatting {
                uri,
                generation,
                request_token,
                tab_size,
                insert_spaces,
            } => {
                let mut context = LspRequestContext::document(uri.clone(), generation);
                context.request_token = request_token;
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentFormatting, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/formatting",
                    json!({
                        "textDocument": { "uri": uri },
                        "options": {
                            "tabSize": tab_size,
                            "insertSpaces": insert_spaces,
                        },
                    }),
                );
            }
            LspClientCommand::RequestRangeFormatting {
                uri,
                range,
                generation,
                tab_size,
                insert_spaces,
            } => {
                let context = LspRequestContext::document_range(uri.clone(), generation, range);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::RangeFormatting, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/rangeFormatting",
                    json!({
                        "textDocument": { "uri": uri },
                        "range": {
                            "start": {
                                "line": range.start.line,
                                "character": range.start.character_utf16,
                            },
                            "end": {
                                "line": range.end.line,
                                "character": range.end.character_utf16,
                            },
                        },
                        "options": {
                            "tabSize": tab_size,
                            "insertSpaces": insert_spaces,
                        },
                    }),
                );
            }
            LspClientCommand::RequestDocumentSymbols { uri, generation } => {
                let context = LspRequestContext::document(uri.clone(), generation);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentSymbols, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/documentSymbol",
                    json!({ "textDocument": { "uri": uri } }),
                );
            }
            LspClientCommand::RequestWorkspaceSymbols {
                query,
                context_uri,
                generation,
            } => {
                let context = LspRequestContext::document(context_uri, generation);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::WorkspaceSymbols, context)
                else {
                    return;
                };
                self.send_request(request_id, "workspace/symbol", json!({ "query": query }));
            }
            LspClientCommand::RequestInlayHints {
                uri,
                range,
                generation,
            } => {
                let context = LspRequestContext::document_range(uri.clone(), generation, range);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::InlayHints, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/inlayHint",
                    json!({
                        "textDocument": { "uri": uri },
                        "range": {
                            "start": {
                                "line": range.start.line,
                                "character": range.start.character_utf16,
                            },
                            "end": {
                                "line": range.end.line,
                                "character": range.end.character_utf16,
                            },
                        },
                    }),
                );
            }
            LspClientCommand::RequestDocumentHighlights {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentHighlights, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/documentHighlight",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestDocumentDiagnostics { uri, generation } => {
                let context = LspRequestContext::document(uri.clone(), generation);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentDiagnostics, context)
                else {
                    return;
                };
                let mut params = json!({
                    "textDocument": { "uri": uri.clone() },
                });
                self.document_diagnostic_latest_requests
                    .insert(uri.clone(), request_id);
                if let Some(identifier) = self
                    .server_capabilities
                    .as_ref()
                    .and_then(|capabilities| capabilities.diagnostic_identifier.as_ref())
                {
                    params["identifier"] = Value::String(identifier.clone());
                }
                if let Some(result_id) = self.document_diagnostic_result_ids.get(&uri) {
                    params["previousResultId"] = Value::String(result_id.clone());
                }
                self.send_request(request_id, "textDocument/diagnostic", params);
            }
            LspClientCommand::RequestDocumentColors { uri, generation } => {
                let context = LspRequestContext::document(uri.clone(), generation);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentColors, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/documentColor",
                    json!({ "textDocument": { "uri": uri } }),
                );
            }
            LspClientCommand::RequestDocumentLinks { uri, generation } => {
                let context = LspRequestContext::document(uri.clone(), generation);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentLinks, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/documentLink",
                    json!({ "textDocument": { "uri": uri } }),
                );
            }
            LspClientCommand::RequestDocumentLinkResolve { link, context } => {
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::DocumentLinkResolve, context)
                else {
                    return;
                };
                self.send_request(request_id, "documentLink/resolve", link.raw);
            }
            LspClientCommand::RequestPrepareRename {
                uri,
                line,
                character_utf16,
                generation,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::PrepareRename, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/prepareRename",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                    }),
                );
            }
            LspClientCommand::RequestRename {
                uri,
                line,
                character_utf16,
                generation,
                new_name,
            } => {
                let context = LspRequestContext::document_position(
                    uri.clone(),
                    generation,
                    line,
                    character_utf16,
                );
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::Rename, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/rename",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character_utf16 },
                        "newName": new_name,
                    }),
                );
            }
            LspClientCommand::RequestCodeActions {
                uri,
                range,
                generation,
                diagnostics,
            } => {
                let context = LspRequestContext::document_range(uri.clone(), generation, range);
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::CodeActions, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "textDocument/codeAction",
                    json!({
                        "textDocument": { "uri": uri },
                        "range": {
                            "start": {
                                "line": range.start.line,
                                "character": range.start.character_utf16,
                            },
                            "end": {
                                "line": range.end.line,
                                "character": range.end.character_utf16,
                            },
                        },
                        "context": { "diagnostics": diagnostics },
                    }),
                );
            }
            LspClientCommand::RequestCodeActionResolve { action, context } => {
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::CodeActionResolve, context)
                else {
                    return;
                };
                self.send_request(request_id, "codeAction/resolve", action.raw);
            }
            LspClientCommand::RequestExecuteCommand { command, context } => {
                let advertised = self
                    .server_capabilities
                    .as_ref()
                    .is_some_and(|capabilities| {
                        capabilities.execute_command
                            && capabilities.execute_commands.contains(&command.command)
                    });
                if !advertised {
                    let request_id = self.next_request_id();
                    let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                        request_id,
                        context,
                        method: PendingRequestKind::ExecuteCommand.method().to_string(),
                        message: format!(
                            "LSP server did not advertise execute command {}",
                            command.command
                        ),
                        completion_candidate_id: None,
                        locally_unsupported: true,
                    });
                    return;
                }
                let Some(request_id) =
                    self.begin_supported_request(PendingRequestKind::ExecuteCommand, context)
                else {
                    return;
                };
                self.send_request(
                    request_id,
                    "workspace/executeCommand",
                    json!({
                        "command": command.command,
                        "arguments": command.arguments,
                    }),
                );
            }
            LspClientCommand::Start { .. } | LspClientCommand::Stop => {}
        }
    }

    fn start_process(
        &mut self,
        project_root: &Path,
        command: &str,
        args: &[String],
        environment: &HashMap<String, String>,
        initialization_options: Value,
        timeout_secs: u64,
    ) {
        if self.stdin.is_some() {
            let _ = self.event_tx.send(LspClientEvent::Error(
                "LSP process is already running".to_string(),
            ));
            return;
        }

        let mut cmd = Command::new(command);
        cmd.args(args);
        cmd.envs(environment);

        let mut child = match cmd
            .current_dir(project_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                let _ = self.event_tx.send(LspClientEvent::Error(format!(
                    "Failed to start LSP command '{}': {}",
                    command, e
                )));
                return;
            }
        };

        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let _ = self.event_tx.send(LspClientEvent::Error(
                    "Failed to capture LSP stdin".to_string(),
                ));
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = self.event_tx.send(LspClientEvent::Error(
                    "Failed to capture LSP stdout".to_string(),
                ));
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while reader.read_line(&mut line).ok().unwrap_or(0) > 0 {
                    line.clear();
                }
            });
        }

        let (incoming_tx, incoming_rx) = mpsc::channel();
        let reader_thread = thread::Builder::new()
            .name("lsp-reader".to_string())
            .spawn(move || {
                read_lsp_messages(stdout, incoming_tx);
            })
            .ok();

        self.child = Some(child);
        self.stdin = Some(Box::new(stdin));
        self.incoming_rx = Some(incoming_rx);
        self.reader_thread = reader_thread;
        self.pending.clear();
        self.open_docs.clear();
        self.document_diagnostic_result_ids.clear();
        self.document_diagnostic_latest_requests.clear();
        self.queued_until_initialized.clear();
        self.initialized = false;
        self.server_capabilities = None;
        self.initialization_options = initialization_options;
        self.request_timeout = Duration::from_secs(timeout_secs.max(1));
        self.next_request_id = 1;

        let request_id = self.next_request_id();
        let pending =
            self.pending_request(PendingRequestKind::Initialize, LspRequestContext::default());
        self.pending.insert(request_id, pending);
        let root_uri = path_to_file_uri(project_root).unwrap_or_default();
        let workspace_name = project_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace");
        self.workspace_folders = vec![(root_uri.clone(), workspace_name.to_string())];
        self.send_request(
            request_id,
            "initialize",
            json!({
                "processId": std::process::id(),
                "clientInfo": { "name": "gargo", "version": env!("CARGO_PKG_VERSION") },
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": workspace_name }],
                "initializationOptions": self.initialization_options.clone(),
                "capabilities": client_capabilities(),
            }),
        );
    }

    fn stop_process(&mut self) {
        self.terminate_process(true);
    }

    fn terminate_process(&mut self, graceful: bool) {
        // `shutdown` is a request, so the server must be allowed to answer it
        // before the one-way `exit` notification is sent.  Only an initialized
        // session may use the graceful LSP shutdown sequence.
        if graceful && self.initialized {
            let shutdown_id = self.next_request_id();
            let shutdown_sent = self.stdin.as_mut().is_some_and(|stdin| {
                write_json_rpc(
                    stdin,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "shutdown",
                        "id": shutdown_id
                    }),
                )
                .is_ok()
            });
            if shutdown_sent {
                self.wait_for_shutdown_response(shutdown_id, SHUTDOWN_RESPONSE_TIMEOUT);
            }

            if let Some(stdin) = &mut self.stdin {
                let _ = write_json_rpc(
                    stdin,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "exit"
                    }),
                );
            }
        }

        // Closing the write half also lets servers which are already shutting
        // down observe EOF.  Do this before waiting for the child so a broken
        // server cannot make the cleanup path depend on an open client pipe.
        self.stdin = None;

        if let Some(mut child) = self.child.take() {
            // Give a cooperative initialized server a short opportunity to
            // consume `exit` before falling back to a hard kill.
            if graceful && self.initialized {
                let deadline = Instant::now() + EXIT_PROCESS_TIMEOUT;
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => thread::sleep(Duration::from_millis(5)),
                        Err(_) => break,
                    }
                }
            }
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }

        self.incoming_rx = None;
        if let Some(join) = self.reader_thread.take() {
            // A language server can leave stdout inherited by a descendant.
            // In that case a blocking join would deadlock the LSP worker even
            // after the direct child has been killed.  Join the normal EOF path
            // when it finishes promptly; otherwise detach the reader.
            let deadline = Instant::now() + READER_JOIN_TIMEOUT;
            while !join.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if join.is_finished() {
                let _ = join.join();
            }
        }
        self.pending.clear();
        self.open_docs.clear();
        self.document_diagnostic_result_ids.clear();
        self.document_diagnostic_latest_requests.clear();
        self.queued_until_initialized.clear();
        self.initialized = false;
        self.server_capabilities = None;
        self.workspace_folders.clear();
        self.initialization_options = Value::Null;
        let _ = self.event_tx.send(LspClientEvent::Stopped);
    }

    fn wait_for_shutdown_response(&mut self, shutdown_id: i64, timeout: Duration) -> bool {
        if self.incoming_rx.is_none() {
            return false;
        }

        let deadline = Instant::now() + timeout;
        loop {
            if self
                .child
                .as_mut()
                .and_then(|child| child.try_wait().ok())
                .flatten()
                .is_some()
            {
                return false;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let wait = remaining.min(Duration::from_millis(10));
            let received = self
                .incoming_rx
                .as_ref()
                .expect("incoming receiver checked above")
                .recv_timeout(wait);
            match received {
                Ok(message)
                    if message.get("method").is_none()
                        && message.get("id").and_then(Value::as_i64) == Some(shutdown_id) =>
                {
                    return true;
                }
                Ok(message) => self.handle_incoming_during_shutdown(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    fn handle_incoming_during_shutdown(&mut self, message: Value) {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // Results for earlier client requests no longer have a consumer:
            // all pending work is cleared immediately after shutdown.
            return;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() {
            // A server may make a final request before acknowledging shutdown;
            // answer it so the shutdown handshake itself cannot deadlock.
            self.handle_server_request(id, method, params);
        } else {
            self.handle_server_notification(method, params);
        }
    }

    fn drain_incoming_messages(&mut self) {
        let Some(rx) = self.incoming_rx.as_ref() else {
            return;
        };
        let mut incoming = Vec::new();
        while let Ok(value) = rx.try_recv() {
            incoming.push(value);
        }
        for value in incoming {
            self.handle_incoming(value);
        }
    }

    fn handle_incoming(&mut self, msg: Value) {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            if let Some(id) = msg.get("id").filter(|id| !id.is_null()).cloned() {
                self.handle_server_request(id, method, params);
            } else {
                self.handle_server_notification(method, params);
            }
            return;
        }

        let response_id = msg.get("id").and_then(Value::as_i64);
        let Some(response_id) = response_id else {
            return;
        };
        let Some(pending) = self.pending.remove(&response_id) else {
            return;
        };

        if let Some(err) = msg.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            if pending.kind == PendingRequestKind::Initialize {
                let _ = self.event_tx.send(LspClientEvent::Error(format!(
                    "LSP initialize request failed: {message}"
                )));
                self.queued_until_initialized.clear();
                self.terminate_process(false);
            } else {
                let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                    request_id: response_id,
                    context: pending.context,
                    method: pending.kind.method().to_string(),
                    message,
                    completion_candidate_id: pending.completion_candidate_id,
                    locally_unsupported: false,
                });
            }
            return;
        }

        match pending.kind {
            PendingRequestKind::Initialize => {
                let capabilities = parse_server_capability_summary(msg.get("result"));
                self.server_capabilities = Some(capabilities.clone());
                self.initialized = true;
                self.send_notification("initialized", json!({}));
                let _ = self.event_tx.send(LspClientEvent::Started { capabilities });

                let queued = std::mem::take(&mut self.queued_until_initialized);
                for cmd in queued {
                    self.handle_initialized_command(cmd);
                }
            }
            PendingRequestKind::Hover => {
                let contents = msg
                    .get("result")
                    .and_then(|v| v.get("contents"))
                    .map(extract_hover_text)
                    .unwrap_or_else(|| "No hover information".to_string());
                let _ = self.event_tx.send(LspClientEvent::HoverResult {
                    request_id: response_id,
                    context: pending.context,
                    contents,
                });
            }
            PendingRequestKind::Definition => {
                let locations = extract_locations(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::DefinitionResult {
                    request_id: response_id,
                    context: pending.context,
                    locations,
                });
            }
            PendingRequestKind::Declaration => {
                let locations = extract_locations(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::DeclarationResult {
                    request_id: response_id,
                    context: pending.context,
                    locations,
                });
            }
            PendingRequestKind::TypeDefinition => {
                let locations = extract_locations(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::TypeDefinitionResult {
                    request_id: response_id,
                    context: pending.context,
                    locations,
                });
            }
            PendingRequestKind::Implementation => {
                let locations = extract_locations(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::ImplementationResult {
                    request_id: response_id,
                    context: pending.context,
                    locations,
                });
            }
            PendingRequestKind::References => {
                let locations = extract_locations(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::ReferencesResult {
                    request_id: response_id,
                    context: pending.context,
                    locations,
                });
            }
            PendingRequestKind::Completion => {
                let completion = parse_completion_result(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::CompletionResult {
                    request_id: response_id,
                    context: pending.context,
                    completion,
                });
            }
            PendingRequestKind::CompletionResolve => {
                if let Some(item) = msg.get("result").and_then(parse_completion_item) {
                    let _ = self.event_tx.send(LspClientEvent::CompletionResolveResult {
                        request_id: response_id,
                        context: pending.context,
                        candidate_id: pending.completion_candidate_id.unwrap_or_default(),
                        item: Box::new(item),
                    });
                } else {
                    let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::CompletionResolve.method().to_string(),
                        message: "LSP returned an invalid completion item".to_string(),
                        completion_candidate_id: pending.completion_candidate_id,
                        locally_unsupported: false,
                    });
                }
            }
            PendingRequestKind::SignatureHelp => {
                let signature_help = msg.get("result").and_then(parse_signature_help);
                let _ = self.event_tx.send(LspClientEvent::SignatureHelpResult {
                    request_id: response_id,
                    context: pending.context,
                    signature_help,
                });
            }
            PendingRequestKind::DocumentFormatting => {
                let event = match parse_text_edits(msg.get("result")) {
                    Ok(edits) => LspClientEvent::DocumentFormattingResult {
                        request_id: response_id,
                        context: pending.context,
                        edits,
                    },
                    Err(message) => LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::DocumentFormatting.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    },
                };
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::RangeFormatting => {
                let event = match parse_text_edits(msg.get("result")) {
                    Ok(edits) => LspClientEvent::RangeFormattingResult {
                        request_id: response_id,
                        context: pending.context,
                        edits,
                    },
                    Err(message) => LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::RangeFormatting.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    },
                };
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::DocumentSymbols => {
                let uri = pending.context.uri.as_deref().unwrap_or_default();
                let symbols = parse_document_symbols(msg.get("result"), uri);
                let _ = self.event_tx.send(LspClientEvent::DocumentSymbolsResult {
                    request_id: response_id,
                    context: pending.context,
                    symbols,
                });
            }
            PendingRequestKind::WorkspaceSymbols => {
                let symbols = parse_workspace_symbols(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::WorkspaceSymbolsResult {
                    request_id: response_id,
                    context: pending.context,
                    symbols,
                });
            }
            PendingRequestKind::InlayHints => {
                let hints = parse_inlay_hints(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::InlayHintsResult {
                    request_id: response_id,
                    context: pending.context,
                    hints,
                });
            }
            PendingRequestKind::DocumentHighlights => {
                let highlights = parse_document_highlights(msg.get("result"));
                let _ = self
                    .event_tx
                    .send(LspClientEvent::DocumentHighlightsResult {
                        request_id: response_id,
                        context: pending.context,
                        highlights,
                    });
            }
            PendingRequestKind::DocumentDiagnostics => {
                if pending.context.uri.as_ref().is_some_and(|uri| {
                    self.document_diagnostic_latest_requests.get(uri) != Some(&response_id)
                }) {
                    return;
                }
                let event = parse_document_diagnostic_report(msg.get("result"))
                    .map(|(result_id, unchanged, diagnostics)| {
                        if let Some(uri) = pending.context.uri.as_ref() {
                            if let Some(result_id) = result_id.as_ref() {
                                self.document_diagnostic_result_ids
                                    .insert(uri.clone(), result_id.clone());
                            } else if !unchanged {
                                self.document_diagnostic_result_ids.remove(uri);
                            }
                        }
                        LspClientEvent::PullDiagnosticsResult {
                            request_id: response_id,
                            context: pending.context.clone(),
                            result_id,
                            unchanged,
                            diagnostics,
                        }
                    })
                    .unwrap_or_else(|message| LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::DocumentDiagnostics.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    });
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::DocumentColors => {
                let colors = parse_document_colors(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::DocumentColorsResult {
                    request_id: response_id,
                    context: pending.context,
                    colors,
                });
            }
            PendingRequestKind::DocumentLinks => {
                let links = parse_document_links(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::DocumentLinksResult {
                    request_id: response_id,
                    context: pending.context,
                    links,
                });
            }
            PendingRequestKind::DocumentLinkResolve => {
                if let Some(link) = msg.get("result").and_then(parse_document_link) {
                    let _ = self
                        .event_tx
                        .send(LspClientEvent::DocumentLinkResolveResult {
                            request_id: response_id,
                            context: pending.context,
                            link: Box::new(link),
                        });
                } else {
                    let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::DocumentLinkResolve.method().to_string(),
                        message: "LSP returned an invalid document link".to_string(),
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    });
                }
            }
            PendingRequestKind::PrepareRename => {
                let (valid, range, placeholder) = parse_prepare_rename_result(msg.get("result"));
                let _ = self.event_tx.send(LspClientEvent::PrepareRenameResult {
                    request_id: response_id,
                    context: pending.context,
                    valid,
                    range,
                    placeholder,
                });
            }
            PendingRequestKind::Rename => {
                let event = match msg.get("result") {
                    Some(Value::Null) => Ok(LspWorkspaceEdit::default()),
                    Some(value) => parse_workspace_edit(value),
                    None => Err("LSP rename response has no result".to_string()),
                }
                .map(|edit| LspClientEvent::RenameResult {
                    request_id: response_id,
                    context: pending.context.clone(),
                    edit,
                })
                .unwrap_or_else(|message| LspClientEvent::RequestFailed {
                    request_id: response_id,
                    context: pending.context,
                    method: PendingRequestKind::Rename.method().to_string(),
                    message,
                    completion_candidate_id: None,
                    locally_unsupported: false,
                });
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::CodeActions => {
                let event = parse_code_actions(msg.get("result"))
                    .map(|actions| LspClientEvent::CodeActionsResult {
                        request_id: response_id,
                        context: pending.context.clone(),
                        actions,
                    })
                    .unwrap_or_else(|message| LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::CodeActions.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    });
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::CodeActionResolve => {
                let event = msg
                    .get("result")
                    .ok_or_else(|| "LSP code action resolve response has no result".to_string())
                    .and_then(parse_code_action)
                    .map(|action| LspClientEvent::CodeActionResolveResult {
                        request_id: response_id,
                        context: pending.context.clone(),
                        action: Box::new(action),
                    })
                    .unwrap_or_else(|message| LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::CodeActionResolve.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    });
                let _ = self.event_tx.send(event);
            }
            PendingRequestKind::ExecuteCommand => {
                let edit = msg.get("result").and_then(|result| {
                    (result.get("changes").is_some() || result.get("documentChanges").is_some())
                        .then(|| parse_workspace_edit(result))
                });
                let event = match edit.transpose() {
                    Ok(edit) => LspClientEvent::ExecuteCommandResult {
                        request_id: response_id,
                        context: pending.context,
                        edit,
                    },
                    Err(message) => LspClientEvent::RequestFailed {
                        request_id: response_id,
                        context: pending.context,
                        method: PendingRequestKind::ExecuteCommand.method().to_string(),
                        message,
                        completion_candidate_id: None,
                        locally_unsupported: false,
                    },
                };
                let _ = self.event_tx.send(event);
            }
        }
    }

    fn handle_server_request(&mut self, id: Value, method: &str, params: Value) {
        if method == "workspace/diagnostic/refresh" {
            self.send_response(id, Value::Null);
            let _ = self
                .event_tx
                .send(LspClientEvent::DiagnosticRefreshRequested);
            return;
        }
        match server_request_response(method, &params, &self.workspace_folders) {
            Ok(result) => self.send_response(id, result),
            Err(error) => self.send_error_response(id, error.code, error.message),
        }
    }

    fn handle_server_notification(&mut self, method: &str, params: Value) {
        match method {
            "textDocument/publishDiagnostics" => self.handle_publish_diagnostics(params),
            "window/logMessage" => {
                let _ = self.event_tx.send(LspClientEvent::LogMessage {
                    message_type: LspMessageType::from_lsp_code(
                        params.get("type").and_then(Value::as_u64),
                    ),
                    message: params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
            "window/showMessage" => {
                let _ = self.event_tx.send(LspClientEvent::ShowMessage {
                    message_type: LspMessageType::from_lsp_code(
                        params.get("type").and_then(Value::as_u64),
                    ),
                    message: params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
            "$/progress" => {
                let token = params.get("token").and_then(parse_progress_token);
                if let Some(token) = token {
                    let _ = self.event_tx.send(LspClientEvent::Progress {
                        token,
                        value: params.get("value").cloned().unwrap_or(Value::Null),
                    });
                }
            }
            _ => {}
        }
    }

    fn handle_publish_diagnostics(&mut self, params: Value) {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let version = params.get("version").and_then(Value::as_i64);
        // Push notifications are best-effort: malformed entries are skipped
        // without discarding valid diagnostics from the same publication.
        let diagnostics = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(parse_lsp_diagnostic).collect())
            .unwrap_or_default();

        let _ = self.event_tx.send(LspClientEvent::PublishDiagnostics {
            uri,
            version,
            diagnostics,
        });
    }

    fn begin_supported_request(
        &mut self,
        kind: PendingRequestKind,
        context: LspRequestContext,
    ) -> Option<i64> {
        self.begin_supported_request_with_candidate(kind, context, None)
    }

    fn begin_supported_request_with_candidate(
        &mut self,
        kind: PendingRequestKind,
        context: LspRequestContext,
        completion_candidate_id: Option<u64>,
    ) -> Option<i64> {
        let request_id = self.next_request_id();
        if !self.request_is_supported(kind) {
            let method = kind.method().to_string();
            let _ = self.event_tx.send(LspClientEvent::RequestFailed {
                request_id,
                context,
                method: method.clone(),
                message: format!("LSP server does not advertise support for {method}"),
                completion_candidate_id,
                locally_unsupported: true,
            });
            return None;
        }

        let mut pending = self.pending_request(kind, context);
        pending.completion_candidate_id = completion_candidate_id;
        self.pending.insert(request_id, pending);
        Some(request_id)
    }

    fn pending_request(
        &self,
        kind: PendingRequestKind,
        context: LspRequestContext,
    ) -> PendingRequest {
        PendingRequest {
            kind,
            context,
            completion_candidate_id: None,
            deadline: Instant::now() + self.request_timeout,
        }
    }

    fn request_is_supported(&self, kind: PendingRequestKind) -> bool {
        let Some(capabilities) = self.server_capabilities.as_ref() else {
            return kind == PendingRequestKind::Initialize;
        };
        match kind {
            PendingRequestKind::Initialize => true,
            PendingRequestKind::Hover => capabilities.hover,
            PendingRequestKind::Definition => capabilities.definition,
            PendingRequestKind::Declaration => capabilities.declaration,
            PendingRequestKind::TypeDefinition => capabilities.type_definition,
            PendingRequestKind::Implementation => capabilities.implementation,
            PendingRequestKind::References => capabilities.references,
            PendingRequestKind::Completion => capabilities.completion,
            PendingRequestKind::CompletionResolve => capabilities.completion_resolve,
            PendingRequestKind::SignatureHelp => capabilities.signature_help,
            PendingRequestKind::DocumentFormatting => capabilities.document_formatting,
            PendingRequestKind::RangeFormatting => capabilities.range_formatting,
            PendingRequestKind::DocumentSymbols => capabilities.document_symbols,
            PendingRequestKind::WorkspaceSymbols => capabilities.workspace_symbols,
            PendingRequestKind::InlayHints => capabilities.inlay_hints,
            PendingRequestKind::DocumentHighlights => capabilities.document_highlight,
            PendingRequestKind::DocumentDiagnostics => capabilities.pull_diagnostics,
            PendingRequestKind::DocumentColors => capabilities.document_color,
            PendingRequestKind::DocumentLinks => capabilities.document_link,
            PendingRequestKind::DocumentLinkResolve => capabilities.document_link_resolve,
            PendingRequestKind::PrepareRename => capabilities.prepare_rename,
            PendingRequestKind::Rename => capabilities.rename,
            PendingRequestKind::CodeActions => capabilities.code_actions,
            PendingRequestKind::CodeActionResolve => capabilities.code_action_resolve,
            PendingRequestKind::ExecuteCommand => capabilities.execute_command,
        }
    }

    fn send_request(&mut self, id: i64, method: &str, params: Value) {
        if let Some(stdin) = &mut self.stdin {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            if let Err(e) = write_json_rpc(stdin, &payload) {
                let _ = self.event_tx.send(LspClientEvent::Error(format!(
                    "Failed to send LSP request '{}': {}",
                    method, e
                )));
            }
        }
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        if let Some(stdin) = &mut self.stdin {
            let payload = json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            });
            if let Err(e) = write_json_rpc(stdin, &payload) {
                let _ = self.event_tx.send(LspClientEvent::Error(format!(
                    "Failed to send LSP notification '{}': {}",
                    method, e
                )));
            }
        }
    }

    fn send_response(&mut self, id: Value, result: Value) {
        self.send_rpc_payload(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }),
            "response",
        );
    }

    fn send_error_response(&mut self, id: Value, code: i64, message: String) {
        self.send_rpc_payload(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": code,
                    "message": message,
                },
            }),
            "error response",
        );
    }

    fn send_rpc_payload(&mut self, payload: &Value, description: &str) {
        if let Some(stdin) = &mut self.stdin
            && let Err(e) = write_json_rpc(stdin, payload)
        {
            let _ = self.event_tx.send(LspClientEvent::Error(format!(
                "Failed to send LSP {description}: {e}"
            )));
        }
    }

    fn next_request_id(&mut self) -> i64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JsonRpcError {
    code: i64,
    message: String,
}

fn server_request_response(
    method: &str,
    params: &Value,
    workspace_folders: &[(String, String)],
) -> Result<Value, JsonRpcError> {
    match method {
        "workspace/configuration" => {
            let item_count = params
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            Ok(Value::Array(vec![Value::Null; item_count]))
        }
        "workspace/workspaceFolders" => Ok(Value::Array(
            workspace_folders
                .iter()
                .map(|(uri, name)| json!({ "uri": uri, "name": name }))
                .collect(),
        )),
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create" => Ok(Value::Null),
        "workspace/applyEdit" => Ok(json!({
            "applied": false,
            "failureReason": "Workspace edits are not applied by this client yet",
        })),
        _ => Err(JsonRpcError {
            code: -32601,
            message: format!("Method not found: {method}"),
        }),
    }
}

fn client_capabilities() -> Value {
    json!({
        "general": {
            "positionEncodings": ["utf-16"],
        },
        "window": {
            "workDoneProgress": true,
        },
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false,
                "willSave": false,
                "willSaveWaitUntil": false,
                "didSave": true,
            },
            "completion": {
                "dynamicRegistration": false,
                "contextSupport": true,
                "insertTextMode": 1,
                "completionItem": {
                    "snippetSupport": true,
                    "documentationFormat": ["markdown", "plaintext"],
                    "insertReplaceSupport": true,
                    "insertTextModeSupport": { "valueSet": [1] },
                    "resolveSupport": {
                        "properties": ["documentation", "detail", "additionalTextEdits"]
                    },
                },
            },
            "hover": {
                "dynamicRegistration": false,
                "contentFormat": ["markdown", "plaintext"],
            },
            "signatureHelp": {
                "dynamicRegistration": false,
                "contextSupport": true,
                "signatureInformation": {
                    "documentationFormat": ["markdown", "plaintext"],
                    "activeParameterSupport": true,
                    "parameterInformation": { "labelOffsetSupport": true },
                },
            },
            "definition": { "dynamicRegistration": false, "linkSupport": true },
            "declaration": { "dynamicRegistration": false, "linkSupport": true },
            "typeDefinition": { "dynamicRegistration": false, "linkSupport": true },
            "implementation": { "dynamicRegistration": false, "linkSupport": true },
            "references": { "dynamicRegistration": false },
            "rename": {
                "dynamicRegistration": false,
                "prepareSupport": true,
                "honorsChangeAnnotations": false,
            },
            "codeAction": {
                "dynamicRegistration": false,
                "isPreferredSupport": true,
                "disabledSupport": true,
                "dataSupport": true,
                "resolveSupport": { "properties": ["edit", "command"] },
            },
            "documentSymbol": {
                "dynamicRegistration": false,
                "hierarchicalDocumentSymbolSupport": true,
            },
            "documentHighlight": { "dynamicRegistration": false },
            "colorProvider": { "dynamicRegistration": false },
            "documentLink": {
                "dynamicRegistration": false,
                "tooltipSupport": true,
            },
            "inlayHint": {
                "dynamicRegistration": false,
            },
            "formatting": { "dynamicRegistration": false },
            "rangeFormatting": { "dynamicRegistration": false },
            "publishDiagnostics": {
                "relatedInformation": true,
                "tagSupport": { "valueSet": [1, 2] },
                "versionSupport": true,
                "codeDescriptionSupport": true,
                "dataSupport": true,
            },
            "diagnostic": {
                "dynamicRegistration": false,
                "relatedDocumentSupport": false,
            },
        },
        "workspace": {
            "workspaceFolders": true,
            // Runtime settings are distinct from initialize-time options. We
            // do not have a per-server settings store/section lookup yet, so
            // advertising workspace/configuration support would be false.
            // A server that requests it despite this capability still gets a
            // compatibility-safe array of null values below.
            "configuration": false,
            "symbol": { "dynamicRegistration": false },
            "workspaceEdit": {
                "documentChanges": true,
                "failureHandling": "transactional",
                "normalizesLineEndings": true,
            },
            "executeCommand": { "dynamicRegistration": false },
            "diagnostics": { "refreshSupport": true },
        },
    })
}

fn capability_enabled(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_sync_kind(value: Option<&Value>) -> LspTextDocumentSyncKind {
    match value.and_then(Value::as_u64) {
        Some(0) => LspTextDocumentSyncKind::None,
        Some(1) => LspTextDocumentSyncKind::Full,
        Some(2) => LspTextDocumentSyncKind::Incremental,
        _ => LspTextDocumentSyncKind::Unknown,
    }
}

fn parse_server_capability_summary(result: Option<&Value>) -> LspServerCapabilitySummary {
    let Some(result) = result else {
        return LspServerCapabilitySummary::default();
    };
    let capabilities = result.get("capabilities").unwrap_or(&Value::Null);
    let server_info = result.get("serverInfo");
    let sync = capabilities.get("textDocumentSync");
    let sync_options = sync.and_then(Value::as_object);
    let completion = capabilities.get("completionProvider");
    let signature_help = capabilities.get("signatureHelpProvider");
    let workspace_symbol = capabilities.get("workspaceSymbolProvider");
    let code_action = capabilities.get("codeActionProvider");
    let rename = capabilities.get("renameProvider");
    let inlay_hint = capabilities.get("inlayHintProvider");
    let diagnostic = capabilities.get("diagnosticProvider");
    let semantic_tokens = capabilities.get("semanticTokensProvider");
    let execute_command = capabilities.get("executeCommandProvider");

    let text_document_sync = if let Some(options) = sync_options {
        parse_sync_kind(options.get("change"))
    } else {
        parse_sync_kind(sync)
    };
    let open_close = if let Some(options) = sync_options {
        options
            .get("openClose")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    } else {
        matches!(
            text_document_sync,
            LspTextDocumentSyncKind::Full | LspTextDocumentSyncKind::Incremental
        )
    };
    let save = sync_options
        .and_then(|options| options.get("save"))
        .is_some_and(|save| !save.is_null() && save != &Value::Bool(false));
    let save_include_text = sync_options
        .and_then(|options| options.get("save"))
        .and_then(|save| save.get("includeText"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    LspServerCapabilitySummary {
        server_name: server_info
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        server_version: server_info
            .and_then(|info| info.get("version"))
            .and_then(Value::as_str)
            .map(str::to_string),
        position_encoding: Some(
            capabilities
                .get("positionEncoding")
                .and_then(Value::as_str)
                .unwrap_or("utf-16")
                .to_string(),
        ),
        text_document_sync,
        open_close,
        save,
        save_include_text,
        completion: capability_enabled(completion),
        completion_resolve: completion
            .and_then(|provider| provider.get("resolveProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        completion_trigger_characters: string_array(
            completion.and_then(|provider| provider.get("triggerCharacters")),
        ),
        hover: capability_enabled(capabilities.get("hoverProvider")),
        signature_help: capability_enabled(signature_help),
        signature_help_trigger_characters: string_array(
            signature_help.and_then(|provider| provider.get("triggerCharacters")),
        ),
        declaration: capability_enabled(capabilities.get("declarationProvider")),
        definition: capability_enabled(capabilities.get("definitionProvider")),
        type_definition: capability_enabled(capabilities.get("typeDefinitionProvider")),
        implementation: capability_enabled(capabilities.get("implementationProvider")),
        references: capability_enabled(capabilities.get("referencesProvider")),
        document_highlight: capability_enabled(capabilities.get("documentHighlightProvider")),
        document_color: capability_enabled(capabilities.get("colorProvider")),
        document_link: capability_enabled(capabilities.get("documentLinkProvider")),
        document_link_resolve: capabilities
            .get("documentLinkProvider")
            .and_then(|provider| provider.get("resolveProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        document_symbols: capability_enabled(capabilities.get("documentSymbolProvider")),
        workspace_symbols: capability_enabled(workspace_symbol),
        workspace_symbol_resolve: workspace_symbol
            .and_then(|provider| provider.get("resolveProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        code_actions: capability_enabled(code_action),
        code_action_resolve: code_action
            .and_then(|provider| provider.get("resolveProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        rename: capability_enabled(rename),
        prepare_rename: rename
            .and_then(|provider| provider.get("prepareProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        document_formatting: capability_enabled(capabilities.get("documentFormattingProvider")),
        range_formatting: capability_enabled(capabilities.get("documentRangeFormattingProvider")),
        on_type_formatting: capability_enabled(
            capabilities.get("documentOnTypeFormattingProvider"),
        ),
        inlay_hints: capability_enabled(inlay_hint),
        inlay_hint_resolve: inlay_hint
            .and_then(|provider| provider.get("resolveProvider"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pull_diagnostics: capability_enabled(diagnostic),
        diagnostic_identifier: diagnostic
            .and_then(|provider| provider.get("identifier"))
            .and_then(Value::as_str)
            .map(str::to_string),
        workspace_diagnostics: diagnostic
            .and_then(|provider| provider.get("workspaceDiagnostics"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        semantic_tokens: capability_enabled(semantic_tokens),
        semantic_token_types: string_array(
            semantic_tokens
                .and_then(|provider| provider.get("legend"))
                .and_then(|legend| legend.get("tokenTypes")),
        ),
        semantic_token_modifiers: string_array(
            semantic_tokens
                .and_then(|provider| provider.get("legend"))
                .and_then(|legend| legend.get("tokenModifiers")),
        ),
        execute_command: capability_enabled(execute_command),
        execute_commands: string_array(
            execute_command.and_then(|provider| provider.get("commands")),
        ),
        workspace_folders: capabilities
            .get("workspace")
            .and_then(|workspace| workspace.get("workspaceFolders"))
            .and_then(|folders| folders.get("supported"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn incremental_content_change(previous: &str, current: &str) -> Option<Value> {
    if previous == current {
        return None;
    }

    let mut common_prefix = 0;
    let mut previous_chars = previous.char_indices();
    let mut current_chars = current.char_indices();
    loop {
        match (previous_chars.next(), current_chars.next()) {
            (Some((previous_index, previous_char)), Some((current_index, current_char)))
                if previous_char == current_char =>
            {
                debug_assert_eq!(previous_index, current_index);
                common_prefix = previous_index + previous_char.len_utf8();
            }
            _ => break,
        }
    }
    // An LSP position cannot point into the middle of a CRLF delimiter.
    // Pull the edit start back so changing just the LF remains representable.
    if common_prefix > 0
        && previous[..common_prefix].ends_with('\r')
        && (previous[common_prefix..].starts_with('\n')
            || current[common_prefix..].starts_with('\n'))
    {
        common_prefix -= 1;
    }

    let mut previous_end = previous.len();
    let mut current_end = current.len();
    while previous_end > common_prefix && current_end > common_prefix {
        let previous_char = previous[..previous_end]
            .chars()
            .next_back()
            .expect("non-empty previous suffix");
        let current_char = current[..current_end]
            .chars()
            .next_back()
            .expect("non-empty current suffix");
        let previous_start = previous_end - previous_char.len_utf8();
        let current_start = current_end - current_char.len_utf8();
        if previous_char == '\n'
            && (previous[..previous_start].ends_with('\r')
                || current[..current_start].ends_with('\r'))
        {
            break;
        }
        if previous_char != current_char
            || previous_start < common_prefix
            || current_start < common_prefix
        {
            break;
        }
        previous_end = previous_start;
        current_end = current_start;
    }

    let start = utf16_position_at(previous, common_prefix);
    let end = utf16_position_at(previous, previous_end);
    Some(json!({
        "range": {
            "start": { "line": start.line, "character": start.character_utf16 },
            "end": { "line": end.line, "character": end.character_utf16 },
        },
        "text": &current[common_prefix..current_end],
    }))
}

fn utf16_position_at(text: &str, byte_offset: usize) -> LspPosition {
    debug_assert!(text.is_char_boundary(byte_offset));
    let prefix = &text[..byte_offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    LspPosition {
        line,
        character_utf16: prefix[line_start..].encode_utf16().count(),
    }
}

fn parse_progress_token(value: &Value) -> Option<LspProgressToken> {
    if let Some(token) = value.as_str() {
        Some(LspProgressToken::String(token.to_string()))
    } else {
        value.as_i64().map(LspProgressToken::Number)
    }
}

fn write_json_rpc(writer: &mut impl Write, payload: &Value) -> Result<(), String> {
    let body = payload.to_string();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .and_then(|_| writer.write_all(body.as_bytes()))
        .and_then(|_| writer.flush())
        .map_err(|e| e.to_string())
}

fn read_lsp_messages(stdout: impl Read, incoming_tx: mpsc::Sender<Value>) {
    let mut reader = BufReader::new(stdout);

    loop {
        let mut content_length = None::<usize>;
        loop {
            let mut line = String::new();
            let Ok(n) = reader.read_line(&mut line) else {
                return;
            };
            if n == 0 {
                return;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("Content-Length")
            {
                content_length = value.trim().parse::<usize>().ok();
            }
        }

        let Some(content_length) = content_length else {
            continue;
        };
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&body)
            && incoming_tx.send(value).is_err()
        {
            return;
        }
    }
}

fn extract_hover_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.to_string(),
        Value::Object(map) => {
            if let Some(v) = map.get("value").and_then(Value::as_str) {
                return v.to_string();
            }
            if let Some(v) = map.get("language").and_then(Value::as_str) {
                return format!("({})", v);
            }
            String::new()
        }
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(extract_hover_text)
                .filter(|s| !s.trim().is_empty())
                .collect();
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn extract_documentation(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map.get("value").and_then(Value::as_str).map(str::to_string),
        Value::Array(_) => {
            let text = extract_hover_text(value);
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn parse_position(value: &Value) -> Option<LspPosition> {
    Some(LspPosition {
        line: value.get("line")?.as_u64()? as usize,
        character_utf16: value.get("character")?.as_u64()? as usize,
    })
}

fn parse_range(value: &Value) -> Option<LspRange> {
    Some(LspRange {
        start: parse_position(value.get("start")?)?,
        end: parse_position(value.get("end")?)?,
    })
}

fn parse_lsp_diagnostic(item: &Value) -> Option<LspDiagnostic> {
    Some(LspDiagnostic {
        range: parse_range(item.get("range")?)?,
        message: item.get("message")?.as_str()?.to_string(),
        severity: LspSeverity::from_lsp_code(item.get("severity").and_then(Value::as_u64)),
        code: item.get("code").and_then(|code| {
            code.as_str()
                .map(|code| LspDiagnosticCode::String(code.to_string()))
                .or_else(|| code.as_i64().map(LspDiagnosticCode::Number))
        }),
        code_description_href: item
            .get("codeDescription")
            .and_then(|description| description.get("href"))
            .and_then(Value::as_str)
            .map(str::to_string),
        source: item
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string),
        tags: item
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_u64)
                    .map(|tag| match tag {
                        1 => LspDiagnosticTag::Unnecessary,
                        2 => LspDiagnosticTag::Deprecated,
                        other => LspDiagnosticTag::Other(other as u32),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        related_information: item
            .get("relatedInformation")
            .and_then(Value::as_array)
            .map(|related| {
                related
                    .iter()
                    .filter_map(|information| {
                        let location = information.get("location")?;
                        Some(LspDiagnosticRelatedInformation {
                            uri: location.get("uri")?.as_str()?.to_string(),
                            range: parse_range(location.get("range")?)?,
                            message: information.get("message")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        data: item.get("data").cloned(),
        server_id: None,
    })
}

fn parse_diagnostic_array(value: &Value) -> Result<Vec<LspDiagnostic>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| "LSP diagnostic report items are not an array".to_string())?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            parse_lsp_diagnostic(item)
                .ok_or_else(|| format!("LSP diagnostic report contains invalid item #{index}"))
        })
        .collect()
}

fn parse_document_diagnostic_report(
    value: Option<&Value>,
) -> Result<(Option<String>, bool, Vec<LspDiagnostic>), String> {
    let report = value
        .filter(|value| !value.is_null())
        .ok_or_else(|| "LSP document diagnostic response has no report".to_string())?;
    let result_id = report
        .get("resultId")
        .and_then(Value::as_str)
        .map(str::to_string);
    match report.get("kind").and_then(Value::as_str) {
        Some("unchanged") => {
            if result_id.is_none() {
                return Err("LSP unchanged diagnostic report has no resultId".to_string());
            }
            Ok((result_id, true, Vec::new()))
        }
        Some("full") | None if report.get("items").is_some() => {
            Ok((result_id, false, parse_diagnostic_array(&report["items"])?))
        }
        Some(kind) => Err(format!("unsupported LSP diagnostic report kind: {kind}")),
        None => Err("LSP diagnostic report has neither kind nor items".to_string()),
    }
}

fn parse_document_symbols(value: Option<&Value>, uri: &str) -> Vec<LspSymbol> {
    fn visit(
        item: &Value,
        inherited_uri: &str,
        depth: usize,
        parent_name: Option<&str>,
        output: &mut Vec<LspSymbol>,
    ) {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return;
        };
        if let Some(location) = item.get("location") {
            let Some(symbol_uri) = location.get("uri").and_then(Value::as_str) else {
                return;
            };
            let Some(range) = location.get("range").and_then(parse_range) else {
                return;
            };
            output.push(LspSymbol {
                name: name.to_string(),
                detail: None,
                kind: item
                    .get("kind")
                    .and_then(Value::as_u64)
                    .map(|kind| kind as u32),
                uri: symbol_uri.to_string(),
                range,
                selection_range: range,
                container_name: item
                    .get("containerName")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                depth: 0,
            });
            return;
        }

        let Some(range) = item.get("range").and_then(parse_range) else {
            return;
        };
        let selection_range = item
            .get("selectionRange")
            .and_then(parse_range)
            .unwrap_or(range);
        output.push(LspSymbol {
            name: name.to_string(),
            detail: item
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string),
            kind: item
                .get("kind")
                .and_then(Value::as_u64)
                .map(|kind| kind as u32),
            uri: inherited_uri.to_string(),
            range,
            selection_range,
            container_name: parent_name.map(str::to_string),
            depth,
        });
        if let Some(children) = item.get("children").and_then(Value::as_array) {
            for child in children {
                visit(child, inherited_uri, depth + 1, Some(name), output);
            }
        }
    }

    let mut output = Vec::new();
    for item in value.and_then(Value::as_array).into_iter().flatten() {
        visit(item, uri, 0, None, &mut output);
    }
    output
}

fn parse_workspace_symbols(value: Option<&Value>) -> Vec<LspSymbol> {
    let mut symbols = Vec::new();
    for item in value.and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(location)) = (
            item.get("name").and_then(Value::as_str),
            item.get("location"),
        ) else {
            continue;
        };
        let (Some(uri), Some(range)) = (
            location.get("uri").and_then(Value::as_str),
            location.get("range").and_then(parse_range),
        ) else {
            // WorkspaceSymbol can omit its range when the server requires a
            // follow-up resolve request. We don't advertise resolve support,
            // so such entries are intentionally not made selectable.
            continue;
        };
        symbols.push(LspSymbol {
            name: name.to_string(),
            detail: None,
            kind: item
                .get("kind")
                .and_then(Value::as_u64)
                .map(|kind| kind as u32),
            uri: uri.to_string(),
            range,
            selection_range: range,
            container_name: item
                .get("containerName")
                .and_then(Value::as_str)
                .map(str::to_string),
            depth: 0,
        });
    }
    symbols
}

fn parse_inlay_hints(value: Option<&Value>) -> Vec<LspInlayHint> {
    let mut hints = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let position = parse_position(item.get("position")?)?;
            let label = match item.get("label")? {
                Value::String(label) => label.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part.get("value").and_then(Value::as_str))
                    .collect::<String>(),
                _ => return None,
            };
            (!label.is_empty()).then(|| LspInlayHint {
                position,
                label,
                kind: item
                    .get("kind")
                    .and_then(Value::as_u64)
                    .map(|kind| kind as u32),
                tooltip: item.get("tooltip").and_then(extract_documentation),
                padding_left: item
                    .get("paddingLeft")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                padding_right: item
                    .get("paddingRight")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect::<Vec<_>>();
    hints.sort_by_key(|hint| (hint.position.line, hint.position.character_utf16));
    hints
}

fn parse_document_highlights(value: Option<&Value>) -> Vec<LspDocumentHighlight> {
    let mut highlights = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let range = parse_range(item.get("range")?)?;
            if range.start > range.end {
                return None;
            }
            let kind = match item.get("kind").and_then(Value::as_u64) {
                Some(2) => LspDocumentHighlightKind::Read,
                Some(3) => LspDocumentHighlightKind::Write,
                _ => LspDocumentHighlightKind::Text,
            };
            Some(LspDocumentHighlight { range, kind })
        })
        .collect::<Vec<_>>();
    highlights
        .sort_by_key(|highlight| (highlight.range.start, highlight.range.end, highlight.kind));
    highlights.dedup();
    highlights
}

fn color_component(value: Option<&Value>) -> Option<u8> {
    let value = value?.as_f64()?;
    value
        .is_finite()
        .then(|| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn parse_document_colors(value: Option<&Value>) -> Vec<LspDocumentColor> {
    let mut colors = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let range = parse_range(item.get("range")?)?;
            if range.start >= range.end {
                return None;
            }
            let color = item.get("color")?;
            Some(LspDocumentColor {
                range,
                red: color_component(color.get("red"))?,
                green: color_component(color.get("green"))?,
                blue: color_component(color.get("blue"))?,
                alpha: color_component(color.get("alpha"))?,
            })
        })
        .collect::<Vec<_>>();
    colors.sort();
    colors.dedup();
    colors
}

fn parse_document_link(value: &Value) -> Option<LspDocumentLink> {
    let range = parse_range(value.get("range")?)?;
    if range.start >= range.end {
        return None;
    }
    Some(LspDocumentLink {
        range,
        target: value
            .get("target")
            .and_then(Value::as_str)
            .map(str::to_string),
        tooltip: value
            .get("tooltip")
            .and_then(Value::as_str)
            .map(str::to_string),
        raw: value.clone(),
    })
}

fn parse_document_links(value: Option<&Value>) -> Vec<LspDocumentLink> {
    let mut links = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_document_link)
        .collect::<Vec<_>>();
    links.sort_by(|left, right| {
        left.range
            .cmp(&right.range)
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.tooltip.cmp(&right.tooltip))
    });
    links.dedup_by(|left, right| {
        left.range == right.range && left.target == right.target && left.tooltip == right.tooltip
    });
    links
}

fn parse_text_edit(value: &Value) -> Option<LspTextEdit> {
    Some(LspTextEdit {
        range: parse_range(value.get("range")?)?,
        new_text: value.get("newText")?.as_str()?.to_string(),
    })
}

fn parse_text_edits(value: Option<&Value>) -> Result<Vec<LspTextEdit>, String> {
    let Some(value) = value else {
        return Err("LSP formatting response has no result".to_string());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let edits = value
        .as_array()
        .ok_or_else(|| "LSP formatting result is not an edit array".to_string())?;
    edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            parse_text_edit(edit)
                .ok_or_else(|| format!("LSP formatting result contains invalid edit #{index}"))
        })
        .collect()
}

/// Parse both WorkspaceEdit encodings while preserving resource operations so
/// the application can reject them before mutating any document.
pub fn parse_workspace_edit(value: &Value) -> Result<LspWorkspaceEdit, String> {
    let mut document_changes = Vec::new();
    if let Some(changes) = value.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            let edits = edits
                .as_array()
                .ok_or_else(|| format!("workspace edit for {uri} is not an edit array"))?
                .iter()
                .map(|edit| {
                    parse_text_edit(edit)
                        .ok_or_else(|| format!("workspace edit for {uri} contains an invalid edit"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            document_changes.push(LspDocumentChange::TextDocumentEdit(LspTextDocumentEdit {
                text_document: LspVersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: None,
                    editor_generation: None,
                },
                edits,
            }));
        }
    }
    if let Some(changes) = value.get("documentChanges").and_then(Value::as_array) {
        for change in changes {
            match change.get("kind").and_then(Value::as_str) {
                Some("create") => document_changes.push(LspDocumentChange::CreateFile {
                    uri: change
                        .get("uri")
                        .and_then(Value::as_str)
                        .ok_or("create resource operation has no URI")?
                        .to_string(),
                }),
                Some("rename") => document_changes.push(LspDocumentChange::RenameFile {
                    old_uri: change
                        .get("oldUri")
                        .and_then(Value::as_str)
                        .ok_or("rename resource operation has no old URI")?
                        .to_string(),
                    new_uri: change
                        .get("newUri")
                        .and_then(Value::as_str)
                        .ok_or("rename resource operation has no new URI")?
                        .to_string(),
                }),
                Some("delete") => document_changes.push(LspDocumentChange::DeleteFile {
                    uri: change
                        .get("uri")
                        .and_then(Value::as_str)
                        .ok_or("delete resource operation has no URI")?
                        .to_string(),
                }),
                Some(kind) => return Err(format!("unsupported resource operation: {kind}")),
                None => {
                    let document = change
                        .get("textDocument")
                        .ok_or("document change has no textDocument")?;
                    let uri = document
                        .get("uri")
                        .and_then(Value::as_str)
                        .ok_or("text document edit has no URI")?
                        .to_string();
                    let version = match document.get("version") {
                        Some(Value::Number(number)) => number.as_i64(),
                        Some(Value::Null) | None => None,
                        Some(_) => return Err(format!("invalid document version for {uri}")),
                    };
                    let edits = change
                        .get("edits")
                        .and_then(Value::as_array)
                        .ok_or_else(|| format!("text document edit for {uri} has no edits"))?
                        .iter()
                        .map(|edit| {
                            parse_text_edit(edit).ok_or_else(|| {
                                format!("text document edit for {uri} contains an invalid edit")
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    document_changes.push(LspDocumentChange::TextDocumentEdit(
                        LspTextDocumentEdit {
                            text_document: LspVersionedTextDocumentIdentifier {
                                uri,
                                version,
                                editor_generation: None,
                            },
                            edits,
                        },
                    ));
                }
            }
        }
    }
    Ok(LspWorkspaceEdit { document_changes })
}

fn parse_prepare_rename_result(value: Option<&Value>) -> (bool, Option<LspRange>, Option<String>) {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return (false, None, None);
    };
    if let Some(range) = parse_range(value) {
        return (true, Some(range), None);
    }
    if let Some(range) = value.get("range").and_then(parse_range) {
        return (
            true,
            Some(range),
            value
                .get("placeholder")
                .and_then(Value::as_str)
                .map(str::to_string),
        );
    }
    let default_behavior = value
        .get("defaultBehavior")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (default_behavior, None, None)
}

fn parse_lsp_command(value: &Value) -> Result<LspCommand, String> {
    Ok(LspCommand {
        title: value
            .get("title")
            .and_then(Value::as_str)
            .ok_or("LSP command has no title")?
            .to_string(),
        command: value
            .get("command")
            .and_then(Value::as_str)
            .ok_or("LSP command has no command identifier")?
            .to_string(),
        arguments: value
            .get("arguments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

fn parse_code_action(value: &Value) -> Result<LspCodeAction, String> {
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .ok_or("LSP code action has no title")?
        .to_string();
    let edit = value.get("edit").map(parse_workspace_edit).transpose()?;
    let command = value.get("command").map(parse_lsp_command).transpose()?;
    Ok(LspCodeAction {
        title,
        kind: value
            .get("kind")
            .and_then(Value::as_str)
            .map(str::to_string),
        is_preferred: value
            .get("isPreferred")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        disabled_reason: value
            .get("disabled")
            .and_then(|disabled| disabled.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_string),
        edit,
        command,
        data: value.get("data").cloned(),
        raw: value.clone(),
    })
}

fn parse_code_actions(value: Option<&Value>) -> Result<Vec<LspCodeAction>, String> {
    let Some(value) = value else {
        return Err("LSP code action response has no result".to_string());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    value
        .as_array()
        .ok_or_else(|| "LSP code action result is not an array".to_string())?
        .iter()
        .map(|item| {
            // A bare Command has a string `command`; CodeAction.command is an
            // object. Normalize both into the picker model.
            if item.get("command").is_some_and(Value::is_string) {
                let command = parse_lsp_command(item)?;
                return Ok(LspCodeAction {
                    title: command.title.clone(),
                    command: Some(command),
                    raw: item.clone(),
                    ..LspCodeAction::default()
                });
            }
            parse_code_action(item)
        })
        .collect()
}

fn parse_completion_item(value: &Value) -> Option<LspCompletionItem> {
    let label = value.get("label")?.as_str()?.to_string();
    let (text_edit, insert_range) = match value.get("textEdit") {
        Some(edit) if edit.get("range").is_some() => (parse_text_edit(edit), None),
        Some(edit) => {
            let new_text = edit.get("newText").and_then(Value::as_str)?.to_string();
            let replace = edit.get("replace").and_then(parse_range)?;
            let insert = edit.get("insert").and_then(parse_range);
            (
                Some(LspTextEdit {
                    range: replace,
                    new_text,
                }),
                insert,
            )
        }
        None => (None, None),
    };

    Some(LspCompletionItem {
        candidate_id: 0,
        source_server: None,
        resolve_available: false,
        resolved: false,
        label,
        detail: value
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_string),
        documentation: value.get("documentation").and_then(extract_documentation),
        sort_text: value
            .get("sortText")
            .and_then(Value::as_str)
            .map(str::to_string),
        filter_text: value
            .get("filterText")
            .and_then(Value::as_str)
            .map(str::to_string),
        insert_text: value
            .get("insertText")
            .and_then(Value::as_str)
            .map(str::to_string),
        text_edit,
        insert_range,
        kind: value.get("kind").and_then(Value::as_u64).map(|v| v as u32),
        insert_text_format: value
            .get("insertTextFormat")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        additional_text_edits: value
            .get("additionalTextEdits")
            .and_then(Value::as_array)
            .map(|edits| edits.iter().filter_map(parse_text_edit).collect())
            .unwrap_or_default(),
        data: value.get("data").cloned(),
        raw: value.clone(),
    })
}

fn parse_completion_result(value: Option<&Value>) -> LspCompletionResult {
    match value {
        Some(Value::Array(items)) => LspCompletionResult {
            is_incomplete: false,
            items: items.iter().filter_map(parse_completion_item).collect(),
        },
        Some(Value::Object(result)) => LspCompletionResult {
            is_incomplete: result
                .get("isIncomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            items: result
                .get("items")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(parse_completion_item).collect())
                .unwrap_or_default(),
        },
        _ => LspCompletionResult::default(),
    }
}

fn completion_item_to_value(item: &LspCompletionItem) -> Value {
    if item.raw.is_object() {
        return item.raw.clone();
    }

    let mut value = json!({ "label": item.label });
    let Some(map) = value.as_object_mut() else {
        return value;
    };
    if let Some(detail) = &item.detail {
        map.insert("detail".to_string(), Value::String(detail.clone()));
    }
    if let Some(documentation) = &item.documentation {
        map.insert(
            "documentation".to_string(),
            json!({ "kind": "markdown", "value": documentation }),
        );
    }
    if let Some(sort_text) = &item.sort_text {
        map.insert("sortText".to_string(), Value::String(sort_text.clone()));
    }
    if let Some(filter_text) = &item.filter_text {
        map.insert("filterText".to_string(), Value::String(filter_text.clone()));
    }
    if let Some(insert_text) = &item.insert_text {
        map.insert("insertText".to_string(), Value::String(insert_text.clone()));
    }
    if let Some(kind) = item.kind {
        map.insert("kind".to_string(), json!(kind));
    }
    if let Some(format) = item.insert_text_format {
        map.insert("insertTextFormat".to_string(), json!(format));
    }
    if let Some(data) = &item.data {
        map.insert("data".to_string(), data.clone());
    }
    value
}

fn parse_parameter_label(value: &Value) -> Option<LspParameterLabel> {
    if let Some(label) = value.as_str() {
        return Some(LspParameterLabel::Simple(label.to_string()));
    }
    let offsets = value.as_array()?;
    if offsets.len() != 2 {
        return None;
    }
    Some(LspParameterLabel::LabelOffsets {
        start: offsets[0].as_u64()? as u32,
        end: offsets[1].as_u64()? as u32,
    })
}

fn parse_signature_help(value: &Value) -> Option<LspSignatureHelp> {
    if value.is_null() {
        return None;
    }
    let signatures = value
        .get("signatures")?
        .as_array()?
        .iter()
        .filter_map(|signature| {
            Some(LspSignatureInformation {
                label: signature.get("label")?.as_str()?.to_string(),
                documentation: signature
                    .get("documentation")
                    .and_then(extract_documentation),
                parameters: signature
                    .get("parameters")
                    .and_then(Value::as_array)
                    .map(|parameters| {
                        parameters
                            .iter()
                            .filter_map(|parameter| {
                                Some(LspParameterInformation {
                                    label: parse_parameter_label(parameter.get("label")?)?,
                                    documentation: parameter
                                        .get("documentation")
                                        .and_then(extract_documentation),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                active_parameter: signature
                    .get("activeParameter")
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
            })
        })
        .collect();

    Some(LspSignatureHelp {
        signatures,
        active_signature: value
            .get("activeSignature")
            .and_then(Value::as_u64)
            .map(|value| value as u32),
        active_parameter: value
            .get("activeParameter")
            .and_then(Value::as_u64)
            .map(|value| value as u32),
    })
}

fn extract_locations(value: Option<&Value>) -> Vec<LspLocation> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(parse_location).collect(),
        Some(Value::Object(_)) => value.and_then(parse_location).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn parse_location(value: &Value) -> Option<LspLocation> {
    let uri = value
        .get("uri")
        .or_else(|| value.get("targetUri"))
        .and_then(Value::as_str)?
        .to_string();
    let range = value
        .get("range")
        .or_else(|| value.get("targetSelectionRange"))
        .or_else(|| value.get("targetRange"));
    let line = range
        .and_then(|v| v.get("start"))
        .and_then(|v| v.get("line"))
        .and_then(Value::as_u64)? as usize;
    let character_utf16 = range
        .and_then(|v| v.get("start"))
        .and_then(|v| v.get("character"))
        .and_then(Value::as_u64)? as usize;
    Some(LspLocation {
        uri,
        line,
        character_utf16,
    })
}

pub fn path_to_file_uri(path: &Path) -> Option<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    // New file-backed buffers do not exist yet, but LSP document URIs still
    // have to be stable before their first save. Canonicalize the file when
    // possible and otherwise canonicalize its nearest existing parent.
    let normalized = absolute.canonicalize().unwrap_or_else(|_| {
        let mut missing = Vec::new();
        let mut ancestor = absolute.as_path();
        while !ancestor.exists() {
            let Some(name) = ancestor.file_name() else {
                return absolute.clone();
            };
            missing.push(name.to_os_string());
            let Some(parent) = ancestor.parent() else {
                return absolute.clone();
            };
            ancestor = parent;
        }
        let mut rebuilt = ancestor
            .canonicalize()
            .unwrap_or_else(|_| ancestor.to_path_buf());
        for component in missing.into_iter().rev() {
            rebuilt.push(component);
        }
        rebuilt
    });
    url::Url::from_file_path(normalized)
        .ok()
        .map(|u| u.to_string())
}

pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let parsed = url::Url::parse(uri).ok()?;
    parsed.to_file_path().ok()
}

pub fn register(registry: &mut CommandRegistry) {
    registry.register(CommandEntry {
        id: "lsp.hover".into(),
        label: "LSP: Hover".into(),
        category: Some("LSP".into()),
        action: Box::new(|_ctx: &CommandContext| {
            CommandEffect::Action(Action::App(AppAction::Integration(
                IntegrationAction::RunPluginCommand {
                    id: "lsp.hover".to_string(),
                },
            )))
        }),
    });

    registry.register(CommandEntry {
        id: "lsp.goto_definition".into(),
        label: "LSP: Go to Definition".into(),
        category: Some("LSP".into()),
        action: Box::new(|_ctx: &CommandContext| {
            CommandEffect::Action(Action::App(AppAction::Integration(
                IntegrationAction::RunPluginCommand {
                    id: "lsp.goto_definition".to_string(),
                },
            )))
        }),
    });

    registry.register(CommandEntry {
        id: "lsp.find_references".into(),
        label: "LSP: Find References".into(),
        category: Some("LSP".into()),
        action: Box::new(|_ctx: &CommandContext| {
            CommandEffect::Action(Action::App(AppAction::Integration(
                IntegrationAction::RunPluginCommand {
                    id: "lsp.find_references".to_string(),
                },
            )))
        }),
    });

    registry.register(CommandEntry {
        id: "lsp.restart".into(),
        label: "LSP: Restart".into(),
        category: Some("LSP".into()),
        action: Box::new(|_ctx: &CommandContext| {
            CommandEffect::Action(Action::App(AppAction::Integration(
                IntegrationAction::RunPluginCommand {
                    id: "lsp.restart".to_string(),
                },
            )))
        }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publish_diagnostics_preserves_range_version_code_tags_related_and_data() {
        let (mut worker, events) = worker_for_test();
        worker.handle_publish_diagnostics(json!({
            "uri": "file:///workspace/main.ts",
            "version": 9,
            "diagnostics": [{
                "range": {
                    "start": {"line": 1, "character": 2},
                    "end": {"line": 3, "character": 4}
                },
                "severity": 1,
                "code": "TS1005",
                "codeDescription": {"href": "https://example.test/TS1005"},
                "source": "typescript",
                "message": "expected token",
                "tags": [1, 2, 99],
                "relatedInformation": [{
                    "location": {
                        "uri": "file:///workspace/lib.ts",
                        "range": {
                            "start": {"line": 7, "character": 1},
                            "end": {"line": 7, "character": 5}
                        }
                    },
                    "message": "declared here"
                }],
                "data": {"fix": true}
            }]
        }));

        let event = events.recv_timeout(Duration::from_secs(1)).unwrap();
        let LspClientEvent::PublishDiagnostics {
            uri,
            version,
            diagnostics,
        } = event
        else {
            panic!("unexpected event")
        };
        assert_eq!(uri, "file:///workspace/main.ts");
        assert_eq!(version, Some(9));
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.range.start.line, 1);
        assert_eq!(diagnostic.range.end.character_utf16, 4);
        assert_eq!(
            diagnostic.code,
            Some(LspDiagnosticCode::String("TS1005".to_string()))
        );
        assert_eq!(diagnostic.tags.len(), 3);
        assert_eq!(diagnostic.related_information[0].message, "declared here");
        assert_eq!(diagnostic.data, Some(json!({"fix": true})));
    }

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::{
        fs,
        io::Cursor,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tempfile::tempdir;

    #[derive(Clone, Default)]
    struct SharedWire(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("wire lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedWire {
        fn messages(&self) -> Vec<Value> {
            let bytes = self.0.lock().expect("wire lock").clone();
            let (tx, rx) = mpsc::channel();
            read_lsp_messages(Cursor::new(bytes), tx);
            rx.into_iter().collect()
        }
    }

    fn worker_for_test() -> (LspClientWorker, mpsc::Receiver<LspClientEvent>) {
        let (_command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        (LspClientWorker::new(command_rx, event_tx), event_rx)
    }

    fn initialized_worker_for_test(
        capabilities: LspServerCapabilitySummary,
    ) -> (LspClientWorker, mpsc::Receiver<LspClientEvent>, SharedWire) {
        let (mut worker, event_rx) = worker_for_test();
        let wire = SharedWire::default();
        worker.stdin = Some(Box::new(wire.clone()));
        worker.initialized = true;
        worker.server_capabilities = Some(capabilities);
        (worker, event_rx, wire)
    }

    fn read_one_json_rpc(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
        let mut content_length = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(None);
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if content_length.is_some() {
                    break;
                }
                continue;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("Content-Length")
            {
                content_length = value.trim().parse::<usize>().ok();
            }
        }

        let Some(content_length) = content_length else {
            return Ok(None);
        };
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body)?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(std::io::Error::other)
    }

    fn fake_server_send(stdout: &mut impl Write, transcript: &mut Vec<Value>, message: Value) {
        transcript.push(json!({ "direction": "server", "message": message.clone() }));
        // libtest can leave a status prefix on stdout.  Terminating that line
        // makes the following Content-Length header independently parseable.
        stdout.write_all(b"\r\n").expect("separate libtest output");
        write_json_rpc(stdout, &message).expect("fake server response");
    }

    /// Re-entered by the end-to-end test as a child process.  Keeping the fake
    /// server in this test module exercises the real Command/stdin/stdout path
    /// without shipping a test executable in the product.
    #[test]
    #[ignore = "stdio fake server subprocess entrypoint"]
    fn fake_lsp_stdio_server_process() {
        let Ok(transcript_path) = std::env::var("GARGO_LSP_E2E_TRANSCRIPT") else {
            return;
        };

        let mut transcript = vec![json!({
            "environment": std::env::var("GARGO_LSP_E2E_ENV").ok(),
            "cwd": std::env::current_dir().ok(),
        })];
        // Read stdin independently from response handling.  This lets the
        // shutdown case detect a protocol violation where the client pipelines
        // `exit` before it has received the `shutdown` response.
        let (client_tx, client_rx) = mpsc::channel();
        thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            while let Some(message) = read_one_json_rpc(&mut reader).expect("client frame") {
                if client_tx.send(message).is_err() {
                    break;
                }
            }
        });
        let stdout = std::io::stdout();
        let mut stdout = stdout.lock();
        let mut sent_configuration_request = false;
        let mut sent_diagnostics = false;

        while let Ok(message) = client_rx.recv() {
            transcript.push(json!({ "direction": "client", "message": message.clone() }));
            let method = message.get("method").and_then(Value::as_str);
            match method {
                Some("initialize") => {
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({
                            "jsonrpc": "2.0",
                            "id": message["id"],
                            "result": {
                                "serverInfo": { "name": "gargo-e2e-fake", "version": "1" },
                                "capabilities": {
                                    "textDocumentSync": {
                                        "openClose": true,
                                        "change": 1,
                                        "save": { "includeText": true }
                                    },
                                    "completionProvider": { "triggerCharacters": ["."] },
                                    "signatureHelpProvider": { "triggerCharacters": ["(", ","] }
                                }
                            }
                        }),
                    );
                }
                Some("initialized") if !sent_configuration_request => {
                    sent_configuration_request = true;
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({
                            "jsonrpc": "2.0",
                            "id": 9001,
                            "method": "workspace/configuration",
                            "params": {
                                "items": [
                                    { "section": "typescript" },
                                    { "section": "javascript" }
                                ]
                            }
                        }),
                    );
                }
                Some("textDocument/didOpen") if !sent_diagnostics => {
                    sent_diagnostics = true;
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": {
                                "uri": message["params"]["textDocument"]["uri"],
                                "diagnostics": [{
                                    "range": {
                                        "start": { "line": 0, "character": 1 },
                                        "end": { "line": 0, "character": 2 }
                                    },
                                    "severity": 2,
                                    "source": "gargo-e2e-fake",
                                    "message": "fake warning"
                                }]
                            }
                        }),
                    );
                }
                Some("textDocument/completion") => {
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({
                            "jsonrpc": "2.0",
                            "id": message["id"],
                            "result": {
                                "isIncomplete": false,
                                "items": [{ "label": "render", "insertText": "render" }]
                            }
                        }),
                    );
                }
                Some("textDocument/signatureHelp") => {
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({
                            "jsonrpc": "2.0",
                            "id": message["id"],
                            "result": {
                                "signatures": [{
                                    "label": "render(component: JSX.Element)",
                                    "parameters": [{ "label": "component: JSX.Element" }]
                                }],
                                "activeSignature": 0,
                                "activeParameter": 0
                            }
                        }),
                    );
                }
                Some("shutdown") => {
                    // Give the reader ample time to observe an incorrectly
                    // pipelined `exit`.  A conforming client is blocked waiting
                    // for the response below, so this receive must time out.
                    let exit_arrived_early =
                        match client_rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(early_message) => {
                                transcript.push(json!({
                                    "direction": "client",
                                    "message": early_message.clone()
                                }));
                                assert_eq!(
                                    early_message.get("method").and_then(Value::as_str),
                                    Some("exit"),
                                    "only exit may follow shutdown"
                                );
                                true
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => false,
                            Err(mpsc::RecvTimeoutError::Disconnected) => false,
                        };
                    fake_server_send(
                        &mut stdout,
                        &mut transcript,
                        json!({ "jsonrpc": "2.0", "id": message["id"], "result": null }),
                    );
                    if exit_arrived_early {
                        break;
                    }
                }
                Some("exit") => break,
                _ => {}
            }
        }

        std::fs::write(
            transcript_path,
            serde_json::to_vec_pretty(&transcript).expect("serialize transcript"),
        )
        .expect("write transcript");
    }

    #[test]
    fn stdio_process_end_to_end_covers_initialize_react_ids_features_and_shutdown() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("react-workspace");
        fs::create_dir_all(&root).expect("workspace");
        let jsx_path = root.join("Component.jsx");
        let tsx_path = root.join("App.tsx");
        fs::write(&jsx_path, "export const Component = () => <div />;\n").expect("jsx file");
        fs::write(&tsx_path, "render(<Component />);\n").expect("tsx file");
        let jsx_uri = path_to_file_uri(&jsx_path).expect("jsx uri");
        let tsx_uri = path_to_file_uri(&tsx_path).expect("tsx uri");
        let root_uri = path_to_file_uri(&root).expect("root uri");
        let transcript_path = root.join("stdio-transcript.json");

        let current_exe = std::env::current_exe().expect("current test executable");
        let module = module_path!()
            .split_once("::")
            .map(|(_, rest)| rest)
            .unwrap_or(module_path!());
        let fake_test = format!("{module}::fake_lsp_stdio_server_process");
        let handle = LspClientHandle::new().expect("LSP client worker");
        handle
            .command_tx
            .send(LspClientCommand::Start {
                project_root: root.clone(),
                command: current_exe.to_string_lossy().into_owned(),
                args: vec![
                    "--quiet".to_string(),
                    "--exact".to_string(),
                    fake_test,
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                environment: HashMap::from([
                    (
                        "GARGO_LSP_E2E_TRANSCRIPT".to_string(),
                        transcript_path.to_string_lossy().into_owned(),
                    ),
                    (
                        "GARGO_LSP_E2E_ENV".to_string(),
                        "visible-to-server".to_string(),
                    ),
                ]),
                initialization_options: json!({
                    "hostInfo": "gargo-e2e",
                    "typescript": { "locale": "ja" }
                }),
                timeout_secs: 3,
            })
            .expect("start command");

        match handle
            .event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("initialize result")
        {
            LspClientEvent::Started { capabilities } => {
                assert_eq!(capabilities.server_name.as_deref(), Some("gargo-e2e-fake"));
                assert_eq!(
                    capabilities.text_document_sync,
                    LspTextDocumentSyncKind::Full
                );
                assert!(capabilities.open_close);
                assert!(capabilities.completion);
                assert_eq!(capabilities.completion_trigger_characters, ["."]);
                assert!(capabilities.signature_help);
                assert_eq!(capabilities.signature_help_trigger_characters, ["(", ","]);
            }
            other => panic!("unexpected initialize event: {other:?}"),
        }

        handle
            .command_tx
            .send(LspClientCommand::SyncFull {
                uri: jsx_uri.clone(),
                language_id: "javascriptreact".to_string(),
                version: 1,
                text: "export const Component = () => <div />;\n".to_string(),
            })
            .expect("open JSX");
        handle
            .command_tx
            .send(LspClientCommand::SyncFull {
                uri: tsx_uri.clone(),
                language_id: "typescriptreact".to_string(),
                version: 1,
                text: "render(<Component />);\n".to_string(),
            })
            .expect("open TSX");
        handle
            .command_tx
            .send(LspClientCommand::RequestCompletion {
                uri: tsx_uri.clone(),
                line: 0,
                character_utf16: 7,
                generation: 41,
                trigger_kind: Some(2),
                trigger_character: Some(".".to_string()),
            })
            .expect("completion request");
        handle
            .command_tx
            .send(LspClientCommand::RequestSignatureHelp {
                uri: tsx_uri.clone(),
                line: 0,
                character_utf16: 7,
                generation: 42,
            })
            .expect("signature request");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_completion = false;
        let mut saw_signature = false;
        let mut saw_diagnostics = false;
        while !(saw_completion && saw_signature && saw_diagnostics) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for feature events");
            match handle
                .event_rx
                .recv_timeout(remaining)
                .expect("feature event")
            {
                LspClientEvent::CompletionResult {
                    context,
                    completion,
                    ..
                } => {
                    assert_eq!(context.uri.as_deref(), Some(tsx_uri.as_str()));
                    assert_eq!(context.generation, 41);
                    assert_eq!(completion.items.len(), 1);
                    assert_eq!(completion.items[0].label, "render");
                    saw_completion = true;
                }
                LspClientEvent::SignatureHelpResult {
                    context,
                    signature_help,
                    ..
                } => {
                    assert_eq!(context.uri.as_deref(), Some(tsx_uri.as_str()));
                    assert_eq!(context.generation, 42);
                    let help = signature_help.expect("signature help payload");
                    assert_eq!(help.signatures[0].label, "render(component: JSX.Element)");
                    saw_signature = true;
                }
                LspClientEvent::PublishDiagnostics {
                    uri,
                    version,
                    diagnostics,
                } => {
                    assert_eq!(uri, jsx_uri);
                    assert_eq!(version, None);
                    assert_eq!(diagnostics.len(), 1);
                    assert_eq!(diagnostics[0].message, "fake warning");
                    assert_eq!(diagnostics[0].source.as_deref(), Some("gargo-e2e-fake"));
                    saw_diagnostics = true;
                }
                LspClientEvent::Error(message) => panic!("LSP E2E error: {message}"),
                _ => {}
            }
        }

        handle
            .command_tx
            .send(LspClientCommand::Stop)
            .expect("stop command");
        loop {
            match handle
                .event_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("stopped event")
            {
                LspClientEvent::Stopped => break,
                LspClientEvent::Error(message) => panic!("shutdown error: {message}"),
                _ => {}
            }
        }

        let transcript: Value =
            serde_json::from_slice(&fs::read(&transcript_path).expect("fake server transcript"))
                .expect("parse fake server transcript");
        let records = transcript.as_array().expect("transcript records");
        assert_eq!(records[0]["environment"], "visible-to-server");
        assert_eq!(records[0]["cwd"], root.to_string_lossy().as_ref());

        let client_messages: Vec<&Value> = records
            .iter()
            .filter(|record| record["direction"] == "client")
            .map(|record| &record["message"])
            .collect();
        let initialize = client_messages
            .iter()
            .copied()
            .find(|message| message["method"] == "initialize")
            .expect("initialize transcript");
        assert_eq!(initialize["params"]["rootUri"], root_uri);
        assert_eq!(initialize["params"]["workspaceFolders"][0]["uri"], root_uri);
        assert_eq!(
            initialize["params"]["workspaceFolders"][0]["name"],
            "react-workspace"
        );
        assert_eq!(
            initialize["params"]["initializationOptions"]["hostInfo"],
            "gargo-e2e"
        );
        assert_eq!(
            initialize["params"]["initializationOptions"]["typescript"]["locale"],
            "ja"
        );
        assert_eq!(
            initialize["params"]["capabilities"]["workspace"]["configuration"],
            false
        );
        assert!(
            initialize["params"]["capabilities"]["textDocument"]
                .get("completion")
                .is_some()
        );
        assert!(
            initialize["params"]["capabilities"]["textDocument"]
                .get("signatureHelp")
                .is_some()
        );

        assert!(
            client_messages
                .iter()
                .any(|message| message["method"] == "initialized")
        );
        let language_ids: HashMap<&str, &str> = client_messages
            .iter()
            .filter(|message| message["method"] == "textDocument/didOpen")
            .filter_map(|message| {
                Some((
                    message["params"]["textDocument"]["uri"].as_str()?,
                    message["params"]["textDocument"]["languageId"].as_str()?,
                ))
            })
            .collect();
        assert_eq!(language_ids.get(jsx_uri.as_str()), Some(&"javascriptreact"));
        assert_eq!(language_ids.get(tsx_uri.as_str()), Some(&"typescriptreact"));

        let configuration_response = client_messages
            .iter()
            .copied()
            .find(|message| message["id"] == 9001 && message.get("method").is_none())
            .expect("workspace/configuration response");
        assert_eq!(configuration_response["result"], json!([null, null]));
        assert!(client_messages.iter().any(|message| {
            message["method"] == "textDocument/completion"
                && message["params"]["context"]["triggerCharacter"] == "."
        }));
        assert!(
            client_messages
                .iter()
                .any(|message| message["method"] == "textDocument/signatureHelp")
        );
        let shutdown_record_index = records
            .iter()
            .position(|record| {
                record["direction"] == "client" && record["message"]["method"] == "shutdown"
            })
            .expect("client shutdown request");
        let shutdown_id = records[shutdown_record_index]["message"]["id"].clone();
        let shutdown_response_record_index = records
            .iter()
            .position(|record| {
                record["direction"] == "server"
                    && record["message"].get("method").is_none()
                    && record["message"].get("id") == Some(&shutdown_id)
            })
            .expect("server shutdown response");
        let exit_record_index = records
            .iter()
            .position(|record| {
                record["direction"] == "client" && record["message"]["method"] == "exit"
            })
            .expect("client exit notification");
        assert!(shutdown_record_index < shutdown_response_record_index);
        assert!(
            shutdown_response_record_index < exit_record_index,
            "client must wait for the shutdown response before sending exit"
        );
    }

    #[test]
    fn extract_hover_text_from_markup_content() {
        let value = json!({"kind": "markdown", "value": "hello"});
        assert_eq!(extract_hover_text(&value), "hello");
    }

    #[test]
    fn extract_locations_from_array() {
        let value = json!([
            {
                "uri": "file:///tmp/a.md",
                "range": { "start": { "line": 3, "character": 7 } }
            }
        ]);
        let locations = extract_locations(Some(&value));
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].line, 3);
        assert_eq!(locations[0].character_utf16, 7);
    }

    #[test]
    fn parses_hierarchical_and_flat_document_symbols() {
        let hierarchical = json!([{
            "name": "Outer",
            "kind": 5,
            "range": {
                "start": { "line": 1, "character": 0 },
                "end": { "line": 8, "character": 1 }
            },
            "selectionRange": {
                "start": { "line": 1, "character": 6 },
                "end": { "line": 1, "character": 11 }
            },
            "children": [{
                "name": "method",
                "kind": 6,
                "range": {
                    "start": { "line": 3, "character": 2 },
                    "end": { "line": 5, "character": 3 }
                },
                "selectionRange": {
                    "start": { "line": 3, "character": 7 },
                    "end": { "line": 3, "character": 13 }
                }
            }]
        }]);
        let symbols = parse_document_symbols(Some(&hierarchical), "file:///tmp/Main.java");
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].depth, 0);
        assert_eq!(symbols[1].depth, 1);
        assert_eq!(symbols[1].container_name.as_deref(), Some("Outer"));
        assert_eq!(symbols[1].selection_range.start.character_utf16, 7);

        let flat = json!([{
            "name": "value",
            "kind": 13,
            "containerName": "module",
            "location": {
                "uri": "file:///tmp/main.ts",
                "range": {
                    "start": { "line": 2, "character": 4 },
                    "end": { "line": 2, "character": 9 }
                }
            }
        }]);
        let symbols = parse_document_symbols(Some(&flat), "file:///ignored");
        assert_eq!(symbols[0].uri, "file:///tmp/main.ts");
        assert_eq!(symbols[0].container_name.as_deref(), Some("module"));
    }

    #[test]
    fn parses_workspace_symbols_and_inlay_label_parts() {
        let workspace = json!([{
            "name": "Widget",
            "kind": 5,
            "location": {
                "uri": "file:///tmp/Widget.java",
                "range": {
                    "start": { "line": 0, "character": 6 },
                    "end": { "line": 0, "character": 12 }
                }
            }
        }]);
        let symbols = parse_workspace_symbols(Some(&workspace));
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "Widget");

        let value = json!([{
            "position": { "line": 3, "character": 7 },
            "label": [{ "value": ": " }, { "value": "String" }],
            "kind": 1,
            "tooltip": { "kind": "markdown", "value": "inferred type" },
            "paddingLeft": true
        }]);
        let hints = parse_inlay_hints(Some(&value));
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].label, ": String");
        assert_eq!(hints[0].tooltip.as_deref(), Some("inferred type"));
        assert!(hints[0].padding_left);
    }

    #[test]
    fn parses_document_highlight_kinds_and_deduplicates_ranges() {
        let value = json!([
            {
                "range": {
                    "start": { "line": 2, "character": 4 },
                    "end": { "line": 2, "character": 8 }
                },
                "kind": 2
            },
            {
                "range": {
                    "start": { "line": 2, "character": 4 },
                    "end": { "line": 2, "character": 8 }
                },
                "kind": 2
            },
            {
                "range": {
                    "start": { "line": 5, "character": 1 },
                    "end": { "line": 5, "character": 3 }
                },
                "kind": 3
            },
            {
                "range": {
                    "start": { "line": 7, "character": 0 },
                    "end": { "line": 7, "character": 1 }
                }
            }
        ]);

        let highlights = parse_document_highlights(Some(&value));
        assert_eq!(highlights.len(), 3);
        assert_eq!(highlights[0].kind, LspDocumentHighlightKind::Read);
        assert_eq!(highlights[1].kind, LspDocumentHighlightKind::Write);
        assert_eq!(highlights[2].kind, LspDocumentHighlightKind::Text);
    }

    #[test]
    fn parses_document_colors_and_links_deterministically() {
        let range = json!({
            "start": { "line": 2, "character": 1 },
            "end": { "line": 2, "character": 8 }
        });
        let colors = parse_document_colors(Some(&json!([
            { "range": range, "color": { "red": 1.5, "green": 0.5, "blue": -1.0, "alpha": 1.0 } },
            { "range": range, "color": { "red": 1.5, "green": 0.5, "blue": -1.0, "alpha": 1.0 } },
            { "range": { "start": { "line": 4, "character": 1 }, "end": { "line": 4, "character": 1 } },
              "color": { "red": 0.0, "green": 0.0, "blue": 0.0, "alpha": 1.0 } }
        ])));
        assert_eq!(colors.len(), 1);
        assert_eq!(
            (
                colors[0].red,
                colors[0].green,
                colors[0].blue,
                colors[0].alpha
            ),
            (255, 128, 0, 255)
        );

        let links = parse_document_links(Some(&json!([
            { "range": range, "tooltip": "Example", "data": 7 },
            { "range": range, "tooltip": "Example", "data": 7 },
            { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
              "target": "https://example.com" }
        ])));
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target.as_deref(), Some("https://example.com"));
        assert_eq!(links[1].tooltip.as_deref(), Some("Example"));
        assert_eq!(links[1].raw["data"], 7);
    }

    #[test]
    fn document_color_and_link_requests_round_trip_with_resolve_context() {
        let capabilities = LspServerCapabilitySummary {
            document_color: true,
            document_link: true,
            document_link_resolve: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.css".to_string();
        let link_value = json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 4 }
            },
            "tooltip": "Example",
            "data": { "id": 9 }
        });
        let link = parse_document_link(&link_value).expect("link");

        worker.handle_initialized_command(LspClientCommand::RequestDocumentColors {
            uri: uri.clone(),
            generation: 3,
        });
        worker.handle_initialized_command(LspClientCommand::RequestDocumentLinks {
            uri: uri.clone(),
            generation: 3,
        });
        worker.handle_initialized_command(LspClientCommand::RequestDocumentLinkResolve {
            link: Box::new(link),
            context: LspRequestContext::document(uri.clone(), 3),
        });
        let messages = wire.messages();
        assert_eq!(messages[0]["method"], "textDocument/documentColor");
        assert_eq!(messages[1]["method"], "textDocument/documentLink");
        assert_eq!(messages[2]["method"], "documentLink/resolve");
        assert_eq!(messages[2]["params"], link_value);

        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 1, "result": [{
                "range": {
                    "start": { "line": 1, "character": 2 },
                    "end": { "line": 1, "character": 6 }
                },
                "color": { "red": 0.25, "green": 0.5, "blue": 0.75, "alpha": 1.0 }
            }]
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 2, "result": [link_value]
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 3, "result": {
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 4 }
                },
                "target": "https://example.com",
                "tooltip": "Example",
                "data": { "id": 9 }
            }
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentColorsResult { context, colors, .. }
                if context.uri.as_deref() == Some(uri.as_str()) && colors.len() == 1
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentLinksResult { context, links, .. }
                if context.generation == 3 && links[0].tooltip.as_deref() == Some("Example")
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentLinkResolveResult { context, link, .. }
                if context.generation == 3
                    && link.target.as_deref() == Some("https://example.com")
        ));
    }

    #[test]
    fn parses_full_and_unchanged_document_diagnostic_reports() {
        let full = json!({
            "kind": "full",
            "resultId": "diag-1",
            "items": [{
                "range": {
                    "start": { "line": 4, "character": 2 },
                    "end": { "line": 4, "character": 7 }
                },
                "severity": 1,
                "code": "E100",
                "source": "example-ls",
                "message": "broken",
                "tags": [1],
                "data": { "fix": 9 }
            }]
        });
        let (result_id, unchanged, diagnostics) =
            parse_document_diagnostic_report(Some(&full)).expect("full report");
        assert_eq!(result_id.as_deref(), Some("diag-1"));
        assert!(!unchanged);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].severity, LspSeverity::Error);
        assert_eq!(diagnostics[0].data, Some(json!({ "fix": 9 })));

        let unchanged_report = json!({ "kind": "unchanged", "resultId": "diag-1" });
        let (result_id, unchanged, diagnostics) =
            parse_document_diagnostic_report(Some(&unchanged_report)).expect("unchanged report");
        assert_eq!(result_id.as_deref(), Some("diag-1"));
        assert!(unchanged);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn document_diagnostic_requests_reuse_result_id_and_parse_response() {
        let capabilities = LspServerCapabilitySummary {
            pull_diagnostics: true,
            diagnostic_identifier: Some("typescript".to_string()),
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        worker.handle_initialized_command(LspClientCommand::RequestDocumentDiagnostics {
            uri: uri.clone(),
            generation: 7,
        });
        let first = wire.messages();
        assert_eq!(first[0]["method"], "textDocument/diagnostic");
        assert_eq!(first[0]["params"]["identifier"], "typescript");
        assert!(first[0]["params"].get("previousResultId").is_none());

        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "kind": "full",
                "resultId": "result-7",
                "items": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 1 }
                    },
                    "message": "pull warning"
                }]
            }
        }));
        assert!(matches!(
            event_rx.try_recv().expect("diagnostic result"),
            LspClientEvent::PullDiagnosticsResult {
                context,
                result_id: Some(result_id),
                unchanged: false,
                diagnostics,
                ..
            } if context.generation == 7
                && result_id == "result-7"
                && diagnostics[0].message == "pull warning"
        ));

        worker.handle_initialized_command(LspClientCommand::RequestDocumentDiagnostics {
            uri,
            generation: 8,
        });
        let messages = wire.messages();
        assert_eq!(messages[1]["params"]["previousResultId"], "result-7");
    }

    #[test]
    fn superseded_document_diagnostic_response_is_discarded() {
        let capabilities = LspServerCapabilitySummary {
            pull_diagnostics: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, _wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        for generation in [4, 5] {
            worker.handle_initialized_command(LspClientCommand::RequestDocumentDiagnostics {
                uri: uri.clone(),
                generation,
            });
        }
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "kind": "full", "resultId": "stale", "items": [] }
        }));
        assert!(event_rx.try_recv().is_err());
        assert!(!worker.document_diagnostic_result_ids.contains_key(&uri));

        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": { "kind": "full", "resultId": "current", "items": [] }
        }));
        assert!(matches!(
            event_rx.try_recv().expect("current result"),
            LspClientEvent::PullDiagnosticsResult { context, .. }
                if context.generation == 5
        ));
        assert_eq!(
            worker
                .document_diagnostic_result_ids
                .get(&uri)
                .map(String::as_str),
            Some("current")
        );
    }

    #[test]
    fn client_capabilities_advertise_the_supported_lsp_surface() {
        let capabilities = client_capabilities();

        assert_eq!(
            capabilities["general"]["positionEncodings"],
            json!(["utf-16"])
        );
        assert_eq!(capabilities["window"]["workDoneProgress"], true);
        assert_eq!(
            capabilities["textDocument"]["completion"]["completionItem"]["snippetSupport"],
            true
        );
        assert_eq!(
            capabilities["textDocument"]["completion"]["completionItem"]["resolveSupport"]["properties"],
            json!(["documentation", "detail", "additionalTextEdits"]),
            "advertise only the completion properties the resolve/apply path preserves"
        );
        assert_eq!(
            capabilities["textDocument"]["hover"]["contentFormat"],
            json!(["markdown", "plaintext"])
        );
        assert_eq!(
            capabilities["textDocument"]["signatureHelp"]["contextSupport"],
            true
        );
        for feature in [
            "synchronization",
            "completion",
            "hover",
            "signatureHelp",
            "declaration",
            "definition",
            "typeDefinition",
            "implementation",
            "references",
            "documentHighlight",
            "colorProvider",
            "documentLink",
            "rename",
            "codeAction",
            "documentSymbol",
            "inlayHint",
            "formatting",
            "rangeFormatting",
            "publishDiagnostics",
            "diagnostic",
        ] {
            assert!(
                capabilities["textDocument"].get(feature).is_some(),
                "missing textDocument capability: {feature}"
            );
        }
        for unsupported in ["onTypeFormatting", "semanticTokens"] {
            assert!(
                capabilities["textDocument"].get(unsupported).is_none(),
                "must not advertise unsupported textDocument capability: {unsupported}"
            );
        }
        assert_eq!(
            capabilities["workspace"]["configuration"], false,
            "initialization_options must not be misrepresented as runtime settings"
        );
        assert_eq!(capabilities["workspace"]["workspaceFolders"], true);
        assert!(capabilities["workspace"].get("symbol").is_some());
        assert!(capabilities["workspace"].get("workspaceEdit").is_some());
        assert!(capabilities["workspace"].get("executeCommand").is_some());
        assert_eq!(
            capabilities["workspace"]["diagnostics"]["refreshSupport"],
            true
        );
        assert!(
            capabilities["workspace"].get("applyEdit").is_none(),
            "must not advertise unsupported workspace capability: applyEdit"
        );
    }

    #[test]
    fn parses_server_capability_summary_from_initialize_result() {
        let result = json!({
            "serverInfo": { "name": "example-ls", "version": "1.2.3" },
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": {
                    "openClose": true,
                    "change": 2,
                    "save": { "includeText": true }
                },
                "completionProvider": {
                    "resolveProvider": true,
                    "triggerCharacters": [".", ":"]
                },
                "hoverProvider": true,
                "signatureHelpProvider": { "triggerCharacters": ["(", ","] },
                "declarationProvider": true,
                "definitionProvider": {},
                "typeDefinitionProvider": true,
                "implementationProvider": true,
                "referencesProvider": true,
                "documentHighlightProvider": true,
                "colorProvider": true,
                "documentLinkProvider": { "resolveProvider": true },
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": { "resolveProvider": true },
                "codeActionProvider": { "resolveProvider": true },
                "renameProvider": { "prepareProvider": true },
                "documentFormattingProvider": true,
                "documentRangeFormattingProvider": true,
                "documentOnTypeFormattingProvider": { "firstTriggerCharacter": ";" },
                "inlayHintProvider": { "resolveProvider": true },
                "diagnosticProvider": {
                    "identifier": "example",
                    "interFileDependencies": true,
                    "workspaceDiagnostics": true
                },
                "semanticTokensProvider": {
                    "legend": {
                        "tokenTypes": ["type", "function"],
                        "tokenModifiers": ["declaration"]
                    },
                    "full": { "delta": true }
                },
                "executeCommandProvider": { "commands": ["example.fix"] },
                "workspace": { "workspaceFolders": { "supported": true } }
            }
        });

        let summary = parse_server_capability_summary(Some(&result));
        assert_eq!(summary.server_name.as_deref(), Some("example-ls"));
        assert_eq!(summary.server_version.as_deref(), Some("1.2.3"));
        assert_eq!(summary.position_encoding.as_deref(), Some("utf-16"));
        assert_eq!(
            summary.text_document_sync,
            LspTextDocumentSyncKind::Incremental
        );
        assert!(summary.open_close);
        assert!(summary.save);
        assert!(summary.save_include_text);
        assert!(summary.completion);
        assert!(summary.completion_resolve);
        assert_eq!(summary.completion_trigger_characters, [".", ":"]);
        assert!(summary.hover);
        assert!(summary.signature_help);
        assert_eq!(summary.signature_help_trigger_characters, ["(", ","]);
        assert!(summary.declaration);
        assert!(summary.definition);
        assert!(summary.type_definition);
        assert!(summary.implementation);
        assert!(summary.references);
        assert!(summary.document_highlight);
        assert!(summary.document_color);
        assert!(summary.document_link);
        assert!(summary.document_link_resolve);
        assert!(summary.document_symbols);
        assert!(summary.workspace_symbols);
        assert!(summary.workspace_symbol_resolve);
        assert!(summary.code_actions);
        assert!(summary.code_action_resolve);
        assert!(summary.rename);
        assert!(summary.prepare_rename);
        assert!(summary.document_formatting);
        assert!(summary.range_formatting);
        assert!(summary.on_type_formatting);
        assert!(summary.inlay_hints);
        assert!(summary.inlay_hint_resolve);
        assert!(summary.pull_diagnostics);
        assert_eq!(summary.diagnostic_identifier.as_deref(), Some("example"));
        assert!(summary.workspace_diagnostics);
        assert!(summary.semantic_tokens);
        assert_eq!(summary.semantic_token_types, ["type", "function"]);
        assert_eq!(summary.semantic_token_modifiers, ["declaration"]);
        assert!(summary.execute_command);
        assert_eq!(summary.execute_commands, ["example.fix"]);
        assert!(summary.workspace_folders);
    }

    #[test]
    fn server_capability_summary_handles_boolean_and_missing_providers() {
        let result = json!({
            "capabilities": {
                "textDocumentSync": 1,
                "completionProvider": false,
                "hoverProvider": false,
                "definitionProvider": true,
                "renameProvider": true
            }
        });
        let summary = parse_server_capability_summary(Some(&result));
        assert_eq!(summary.position_encoding.as_deref(), Some("utf-16"));
        assert_eq!(summary.text_document_sync, LspTextDocumentSyncKind::Full);
        assert!(summary.open_close);
        assert!(!summary.completion);
        assert!(!summary.hover);
        assert!(summary.definition);
        assert!(summary.rename);
        assert!(!summary.prepare_rename);
        assert!(!summary.references);
        assert!(!summary.document_highlight);
        assert!(!summary.document_color);
        assert!(!summary.document_link);
        assert!(!summary.document_link_resolve);
        assert!(!summary.save);
        assert!(!summary.save_include_text);
    }

    #[test]
    fn unsupported_requests_fail_locally_without_writing_to_the_wire() {
        let (mut worker, event_rx, wire) =
            initialized_worker_for_test(LspServerCapabilitySummary::default());
        let uri = "file:///repo/Main.java".to_string();
        let position = (3, 5);

        for command in [
            LspClientCommand::RequestHover {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 10,
            },
            LspClientCommand::RequestDefinition {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 11,
            },
            LspClientCommand::RequestDeclaration {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 12,
            },
            LspClientCommand::RequestTypeDefinition {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 13,
            },
            LspClientCommand::RequestImplementation {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 14,
            },
            LspClientCommand::RequestReferences {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 15,
            },
            LspClientCommand::RequestCompletion {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 16,
                trigger_kind: Some(1),
                trigger_character: None,
            },
            LspClientCommand::RequestCompletionResolve {
                item: Box::new(LspCompletionItem::default()),
                context: LspCompletionContext {
                    uri: uri.clone(),
                    generation: 17,
                    line: position.0,
                    character_utf16: position.1,
                },
            },
            LspClientCommand::RequestSignatureHelp {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 18,
            },
            LspClientCommand::RequestDocumentHighlights {
                uri: uri.clone(),
                line: position.0,
                character_utf16: position.1,
                generation: 19,
            },
            LspClientCommand::RequestDocumentColors {
                uri: uri.clone(),
                generation: 20,
            },
            LspClientCommand::RequestDocumentLinks {
                uri: uri.clone(),
                generation: 21,
            },
            LspClientCommand::RequestDocumentLinkResolve {
                link: Box::new(LspDocumentLink {
                    range: LspRange {
                        start: LspPosition {
                            line: 1,
                            character_utf16: 0,
                        },
                        end: LspPosition {
                            line: 1,
                            character_utf16: 4,
                        },
                    },
                    target: None,
                    tooltip: None,
                    raw: json!({ "range": {
                        "start": { "line": 1, "character": 0 },
                        "end": { "line": 1, "character": 4 }
                    }}),
                }),
                context: LspRequestContext::document(uri, 22),
            },
        ] {
            worker.handle_initialized_command(command);
        }

        let expected_methods = [
            "textDocument/hover",
            "textDocument/definition",
            "textDocument/declaration",
            "textDocument/typeDefinition",
            "textDocument/implementation",
            "textDocument/references",
            "textDocument/completion",
            "completionItem/resolve",
            "textDocument/signatureHelp",
            "textDocument/documentHighlight",
            "textDocument/documentColor",
            "textDocument/documentLink",
            "documentLink/resolve",
        ];
        for (index, expected_method) in expected_methods.into_iter().enumerate() {
            match event_rx.try_recv().expect("local request failure") {
                LspClientEvent::RequestFailed {
                    request_id,
                    context,
                    method,
                    message,
                    ..
                } => {
                    assert_eq!(request_id, index as i64 + 1);
                    assert_eq!(method, expected_method);
                    assert!(context.uri.is_some());
                    assert!(message.contains(expected_method));
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(event_rx.try_recv().is_err());
        assert!(worker.pending.is_empty());
        assert!(wire.messages().is_empty());
    }

    #[test]
    fn declaration_type_definition_and_implementation_round_trip_locations() {
        let capabilities = LspServerCapabilitySummary {
            declaration: true,
            type_definition: true,
            implementation: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        for command in [
            LspClientCommand::RequestDeclaration {
                uri: uri.clone(),
                line: 2,
                character_utf16: 7,
                generation: 31,
            },
            LspClientCommand::RequestTypeDefinition {
                uri: uri.clone(),
                line: 2,
                character_utf16: 7,
                generation: 32,
            },
            LspClientCommand::RequestImplementation {
                uri,
                line: 2,
                character_utf16: 7,
                generation: 33,
            },
        ] {
            worker.handle_initialized_command(command);
        }

        assert_eq!(
            wire.messages()
                .iter()
                .map(|message| message["method"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "textDocument/declaration",
                "textDocument/typeDefinition",
                "textDocument/implementation",
            ]
        );

        for request_id in 1..=3 {
            worker.handle_incoming(json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": [{
                    "targetUri": format!("file:///repo/target-{request_id}.ts"),
                    "targetSelectionRange": {
                        "start": { "line": request_id, "character": request_id + 4 },
                        "end": { "line": request_id, "character": request_id + 5 }
                    }
                }]
            }));
        }

        let assert_result = |event: LspClientEvent, expected_generation, expected_id| {
            let (request_id, context, locations) = match event {
                LspClientEvent::DeclarationResult {
                    request_id,
                    context,
                    locations,
                }
                | LspClientEvent::TypeDefinitionResult {
                    request_id,
                    context,
                    locations,
                }
                | LspClientEvent::ImplementationResult {
                    request_id,
                    context,
                    locations,
                } => (request_id, context, locations),
                other => panic!("unexpected event: {other:?}"),
            };
            assert_eq!(request_id, expected_id);
            assert_eq!(context.generation, expected_generation);
            assert_eq!((context.line, context.character_utf16), (Some(2), Some(7)));
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].line, expected_id as usize);
            assert_eq!(locations[0].character_utf16, expected_id as usize + 4);
        };
        assert_result(event_rx.try_recv().unwrap(), 31, 1);
        assert_result(event_rx.try_recv().unwrap(), 32, 2);
        assert_result(event_rx.try_recv().unwrap(), 33, 3);
    }

    #[test]
    fn symbols_inlay_hints_and_document_highlights_use_gated_protocol_methods() {
        let capabilities = LspServerCapabilitySummary {
            document_symbols: true,
            workspace_symbols: true,
            inlay_hints: true,
            document_highlight: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        worker.handle_initialized_command(LspClientCommand::RequestDocumentSymbols {
            uri: uri.clone(),
            generation: 40,
        });
        worker.handle_initialized_command(LspClientCommand::RequestWorkspaceSymbols {
            query: "widget".to_string(),
            context_uri: uri.clone(),
            generation: 40,
        });
        worker.handle_initialized_command(LspClientCommand::RequestInlayHints {
            uri: uri.clone(),
            range: LspRange {
                start: LspPosition {
                    line: 3,
                    character_utf16: 0,
                },
                end: LspPosition {
                    line: 9,
                    character_utf16: 4,
                },
            },
            generation: 40,
        });
        worker.handle_initialized_command(LspClientCommand::RequestDocumentHighlights {
            uri,
            line: 4,
            character_utf16: 6,
            generation: 40,
        });

        let messages = wire.messages();
        assert_eq!(messages[0]["method"], "textDocument/documentSymbol");
        assert_eq!(messages[1]["method"], "workspace/symbol");
        assert_eq!(messages[1]["params"]["query"], "widget");
        assert_eq!(messages[2]["method"], "textDocument/inlayHint");
        assert_eq!(messages[2]["params"]["range"]["start"]["line"], 3);
        assert_eq!(messages[3]["method"], "textDocument/documentHighlight");
        assert_eq!(messages[3]["params"]["position"]["character"], 6);

        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 1, "result": [{
                "name": "main", "kind": 12,
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 1, "character": 1 }
                },
                "selectionRange": {
                    "start": { "line": 0, "character": 3 },
                    "end": { "line": 0, "character": 7 }
                }
            }]
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 2, "result": [{
                "name": "Widget", "kind": 5,
                "location": {
                    "uri": "file:///repo/widget.ts",
                    "range": {
                        "start": { "line": 2, "character": 6 },
                        "end": { "line": 2, "character": 12 }
                    }
                }
            }]
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 3, "result": [{
                "position": { "line": 3, "character": 4 },
                "label": ": number"
            }]
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 4, "result": [{
                "range": {
                    "start": { "line": 4, "character": 2 },
                    "end": { "line": 4, "character": 8 }
                },
                "kind": 3
            }]
        }));

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentSymbolsResult { symbols, .. } if symbols.len() == 1
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::WorkspaceSymbolsResult { symbols, .. } if symbols.len() == 1
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::InlayHintsResult { hints, .. }
                if hints.len() == 1 && hints[0].label == ": number"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentHighlightsResult { context, highlights, .. }
                if context.generation == 40
                    && context.line == Some(4)
                    && context.character_utf16 == Some(6)
                    && highlights.len() == 1
                    && highlights[0].kind == LspDocumentHighlightKind::Write
        ));
    }

    #[test]
    fn rename_code_action_and_execute_command_round_trip_typed_results() {
        let capabilities = LspServerCapabilitySummary {
            rename: true,
            prepare_rename: true,
            code_actions: true,
            code_action_resolve: true,
            execute_command: true,
            execute_commands: vec!["source.organizeImports".to_string()],
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        worker.handle_initialized_command(LspClientCommand::RequestPrepareRename {
            uri: uri.clone(),
            line: 2,
            character_utf16: 4,
            generation: 8,
        });
        worker.handle_initialized_command(LspClientCommand::RequestRename {
            uri: uri.clone(),
            line: 2,
            character_utf16: 4,
            generation: 8,
            new_name: "renamed".to_string(),
        });
        let range = LspRange {
            start: LspPosition {
                line: 2,
                character_utf16: 4,
            },
            end: LspPosition {
                line: 2,
                character_utf16: 4,
            },
        };
        worker.handle_initialized_command(LspClientCommand::RequestCodeActions {
            uri: uri.clone(),
            range,
            generation: 8,
            diagnostics: vec![json!({
                "range": { "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 6 } },
                "message": "missing import"
            })],
        });
        worker.handle_initialized_command(LspClientCommand::RequestExecuteCommand {
            command: LspCommand {
                title: "Organize".to_string(),
                command: "source.organizeImports".to_string(),
                arguments: vec![json!({ "uri": uri })],
            },
            context: LspRequestContext::document("file:///repo/main.ts", 8),
        });

        let messages = wire.messages();
        assert_eq!(messages[0]["method"], "textDocument/prepareRename");
        assert_eq!(messages[1]["method"], "textDocument/rename");
        assert_eq!(messages[1]["params"]["newName"], "renamed");
        assert_eq!(messages[2]["method"], "textDocument/codeAction");
        assert_eq!(
            messages[2]["params"]["context"]["diagnostics"][0]["message"],
            "missing import"
        );
        assert_eq!(messages[3]["method"], "workspace/executeCommand");

        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "range": { "start": { "line": 2, "character": 1 }, "end": { "line": 2, "character": 6 } }, "placeholder": "value" }
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 2,
            "result": { "changes": { "file:///repo/main.ts": [{ "range": { "start": { "line": 2, "character": 1 }, "end": { "line": 2, "character": 6 } }, "newText": "renamed" }] } }
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0", "id": 3,
            "result": [{ "title": "Add import", "kind": "quickfix", "data": { "id": 3 } }]
        }));
        worker.handle_incoming(json!({ "jsonrpc": "2.0", "id": 4, "result": null }));

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::PrepareRenameResult { valid: true, placeholder: Some(value), .. }
                if value == "value"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::RenameResult { edit, .. } if edit.document_changes.len() == 1
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::CodeActionsResult { actions, .. }
                if actions[0].data == Some(json!({ "id": 3 }))
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::ExecuteCommandResult { edit: None, .. }
        ));
    }

    #[test]
    fn expired_feature_request_emits_failure_and_late_response_is_ignored() {
        let capabilities = LspServerCapabilitySummary {
            hover: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        worker.request_timeout = Duration::from_secs(5);
        worker.handle_initialized_command(LspClientCommand::RequestHover {
            uri: "file:///repo/main.ts".to_string(),
            line: 0,
            character_utf16: 3,
            generation: 21,
        });
        worker.pending.get_mut(&1).expect("pending hover").deadline = Instant::now();

        worker.expire_pending_requests();
        match event_rx.try_recv().expect("timeout failure") {
            LspClientEvent::RequestFailed {
                request_id,
                context,
                method,
                message,
                ..
            } => {
                assert_eq!(request_id, 1);
                assert_eq!(context.generation, 21);
                assert_eq!(method, "textDocument/hover");
                assert!(message.contains("5s"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(worker.pending.is_empty());
        assert_eq!(wire.messages()[0]["method"], "textDocument/hover");

        worker.handle_incoming(json!({ "jsonrpc": "2.0", "id": 1, "result": null }));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn initialize_timeout_clears_queue_and_stops_runtime() {
        let (mut worker, event_rx, _wire) =
            initialized_worker_for_test(LspServerCapabilitySummary::default());
        worker.initialized = false;
        worker.request_timeout = Duration::from_secs(3);
        worker
            .queued_until_initialized
            .push(LspClientCommand::DidClose {
                uri: "file:///repo/stale.ts".to_string(),
            });
        worker.pending.insert(
            1,
            PendingRequest {
                kind: PendingRequestKind::Initialize,
                context: LspRequestContext::default(),
                completion_candidate_id: None,
                deadline: Instant::now(),
            },
        );

        worker.expire_pending_requests();

        assert!(worker.pending.is_empty());
        assert!(worker.queued_until_initialized.is_empty());
        assert!(worker.stdin.is_none());
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Error(message) if message.contains("3s")
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Stopped
        ));
    }

    #[test]
    fn full_sync_honors_open_close_and_save_without_text() {
        let capabilities = LspServerCapabilitySummary {
            text_document_sync: LspTextDocumentSyncKind::Full,
            open_close: true,
            save: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, _event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();

        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 1,
            text: "const answer = 41;\n".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 2,
            text: "const answer = 42;\n".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 3,
            text: "const answer = 42;\n".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 3,
            text: "const answer = 99;\n".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 2,
            text: "const answer = 99;\n".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::DidSave {
            uri: uri.clone(),
            text: "const answer = 42;\n".to_string(),
        });

        let document = worker.open_docs.get(&uri).expect("open document state");
        assert_eq!(document.version, 3);
        assert_eq!(document.text, "const answer = 42;\n");

        worker.handle_initialized_command(LspClientCommand::DidClose { uri: uri.clone() });
        assert!(!worker.open_docs.contains_key(&uri));

        let messages = wire.messages();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["method"], "textDocument/didOpen");
        assert_eq!(
            messages[0]["params"]["textDocument"]["languageId"],
            "typescript"
        );
        assert_eq!(messages[1]["method"], "textDocument/didChange");
        assert_eq!(
            messages[1]["params"]["contentChanges"],
            json!([{ "text": "const answer = 42;\n" }])
        );
        assert_eq!(messages[2]["method"], "textDocument/didSave");
        assert!(messages[2]["params"].get("text").is_none());
        assert_eq!(messages[3]["method"], "textDocument/didClose");
    }

    #[test]
    fn incremental_sync_emits_one_utf16_range_change() {
        let capabilities = LspServerCapabilitySummary {
            text_document_sync: LspTextDocumentSyncKind::Incremental,
            open_close: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, _event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();

        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 7,
            text: "a😀b\ntail".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "typescript".to_string(),
            version: 8,
            text: "a😁B\ntail".to_string(),
        });

        let messages = wire.messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["method"], "textDocument/didOpen");
        assert_eq!(messages[1]["method"], "textDocument/didChange");
        assert_eq!(
            messages[1]["params"]["contentChanges"],
            json!([{
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 0, "character": 4 }
                },
                "text": "😁B"
            }])
        );
        assert_eq!(worker.open_docs[&uri].version, 8);
        assert_eq!(worker.open_docs[&uri].text, "a😁B\ntail");
    }

    #[test]
    fn incremental_change_never_splits_a_crlf_delimiter() {
        let change = incremental_content_change("a\r\nfoo", "a\nfoo").expect("change");
        assert_eq!(
            change,
            json!({
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 1, "character": 0 }
                },
                "text": "\n"
            })
        );

        let change = incremental_content_change("a\r\n", "a\rX").expect("change");
        assert_eq!(
            change["range"]["start"],
            json!({ "line": 0, "character": 1 })
        );
        assert_eq!(change["range"]["end"], json!({ "line": 1, "character": 0 }));
    }

    #[test]
    fn sync_none_and_disabled_lifecycle_emit_no_notifications() {
        let capabilities = LspServerCapabilitySummary {
            text_document_sync: LspTextDocumentSyncKind::None,
            open_close: false,
            save: false,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, _event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/Main.java".to_string();

        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "java".to_string(),
            version: 1,
            text: "class Main {}".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::DidSave {
            uri: uri.clone(),
            text: "class Main {}".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::DidClose { uri });

        assert!(worker.open_docs.is_empty());
        assert!(wire.messages().is_empty());
    }

    #[test]
    fn save_include_text_and_sync_without_open_close_are_honored() {
        let capabilities = LspServerCapabilitySummary {
            text_document_sync: LspTextDocumentSyncKind::Full,
            open_close: false,
            save: true,
            save_include_text: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, _event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.js".to_string();

        worker.handle_initialized_command(LspClientCommand::SyncFull {
            uri: uri.clone(),
            language_id: "javascript".to_string(),
            version: 1,
            text: "let value = 1;".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::DidSave {
            uri: uri.clone(),
            text: "let value = 1;".to_string(),
        });
        worker.handle_initialized_command(LspClientCommand::DidClose { uri });

        let messages = wire.messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["method"], "textDocument/didChange");
        assert_eq!(
            messages[0]["params"]["contentChanges"],
            json!([{ "text": "let value = 1;" }])
        );
        assert_eq!(messages[1]["method"], "textDocument/didSave");
        assert_eq!(messages[1]["params"]["text"], "let value = 1;");
    }

    #[test]
    fn server_requests_return_protocol_compliant_results() {
        let folders = vec![("file:///repo".to_string(), "repo".to_string())];
        let configuration = server_request_response(
            "workspace/configuration",
            &json!({ "items": [{ "section": "java" }, { "section": "typescript" }] }),
            &folders,
        )
        .expect("configuration response");
        assert_eq!(configuration, json!([null, null]));

        for method in [
            "client/registerCapability",
            "client/unregisterCapability",
            "window/workDoneProgress/create",
        ] {
            assert_eq!(
                server_request_response(method, &json!({}), &folders).unwrap(),
                Value::Null
            );
        }

        assert_eq!(
            server_request_response("workspace/workspaceFolders", &Value::Null, &folders).unwrap(),
            json!([{ "uri": "file:///repo", "name": "repo" }])
        );

        let apply_edit = server_request_response(
            "workspace/applyEdit",
            &json!({ "edit": { "changes": {} } }),
            &folders,
        )
        .unwrap();
        assert_eq!(apply_edit["applied"], false);
        assert!(apply_edit["failureReason"].as_str().is_some());

        let error = server_request_response("example/unknown", &Value::Null, &folders)
            .expect_err("unknown request must fail");
        assert_eq!(error.code, -32601);
        assert!(error.message.contains("example/unknown"));
    }

    #[test]
    fn diagnostic_refresh_request_is_acknowledged_and_forwarded() {
        let (mut worker, event_rx, wire) =
            initialized_worker_for_test(LspServerCapabilitySummary::default());
        worker.handle_server_request(json!(81), "workspace/diagnostic/refresh", Value::Null);

        let messages = wire.messages();
        assert_eq!(messages[0]["id"], 81);
        assert_eq!(messages[0]["result"], Value::Null);
        assert!(matches!(
            event_rx.try_recv().expect("refresh event"),
            LspClientEvent::DiagnosticRefreshRequested
        ));
    }

    #[test]
    fn parses_completion_list_and_all_supported_item_fields() {
        let result = json!({
            "isIncomplete": true,
            "items": [{
                "label": "println!",
                "detail": "macro",
                "documentation": { "kind": "markdown", "value": "Print a line." },
                "sortText": "001",
                "filterText": "println",
                "insertText": "println!($1)",
                "kind": 15,
                "insertTextFormat": 2,
                "textEdit": {
                    "range": {
                        "start": { "line": 2, "character": 4 },
                        "end": { "line": 2, "character": 7 }
                    },
                    "newText": "println!($1)"
                },
                "additionalTextEdits": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 0 }
                    },
                    "newText": "use std::println;\n"
                }],
                "data": { "resolve": 7 }
            }]
        });

        let completion = parse_completion_result(Some(&result));
        assert!(completion.is_incomplete);
        assert_eq!(completion.items.len(), 1);
        let item = &completion.items[0];
        assert_eq!(item.label, "println!");
        assert_eq!(item.detail.as_deref(), Some("macro"));
        assert_eq!(item.documentation.as_deref(), Some("Print a line."));
        assert_eq!(item.sort_text.as_deref(), Some("001"));
        assert_eq!(item.filter_text.as_deref(), Some("println"));
        assert_eq!(item.insert_text.as_deref(), Some("println!($1)"));
        assert_eq!(item.kind, Some(15));
        assert_eq!(item.insert_text_format, Some(2));
        let edit = item.text_edit.as_ref().expect("text edit");
        assert_eq!(edit.range.start.line, 2);
        assert_eq!(edit.range.start.character_utf16, 4);
        assert_eq!(edit.range.end.character_utf16, 7);
        assert_eq!(edit.new_text, "println!($1)");
        assert_eq!(item.additional_text_edits.len(), 1);
        assert_eq!(
            item.additional_text_edits[0].new_text,
            "use std::println;\n"
        );
        assert_eq!(item.data, Some(json!({ "resolve": 7 })));
        assert_eq!(completion_item_to_value(item), result["items"][0]);
    }

    #[test]
    fn parses_workspace_edit_changes_document_changes_and_resource_operations() {
        let edit = parse_workspace_edit(&json!({
            "changes": {
                "file:///repo/a.ts": [{
                    "range": {
                        "start": { "line": 0, "character": 1 },
                        "end": { "line": 0, "character": 3 }
                    },
                    "newText": "alpha"
                }]
            },
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///repo/b.ts", "version": 7 },
                    "edits": [{
                        "range": {
                            "start": { "line": 1, "character": 2 },
                            "end": { "line": 1, "character": 4 }
                        },
                        "newText": "beta"
                    }]
                },
                { "kind": "create", "uri": "file:///repo/c.ts" },
                {
                    "kind": "rename",
                    "oldUri": "file:///repo/old.ts",
                    "newUri": "file:///repo/new.ts"
                },
                { "kind": "delete", "uri": "file:///repo/dead.ts" }
            ]
        }))
        .expect("workspace edit");

        assert_eq!(edit.document_changes.len(), 5);
        assert!(matches!(
            &edit.document_changes[0],
            LspDocumentChange::TextDocumentEdit(document)
                if document.text_document.uri == "file:///repo/a.ts"
                    && document.text_document.version.is_none()
                    && document.edits[0].new_text == "alpha"
        ));
        assert!(matches!(
            &edit.document_changes[1],
            LspDocumentChange::TextDocumentEdit(document)
                if document.text_document.uri == "file:///repo/b.ts"
                    && document.text_document.version == Some(7)
                    && document.edits[0].range.start.character_utf16 == 2
        ));
        assert!(matches!(
            &edit.document_changes[2],
            LspDocumentChange::CreateFile { uri } if uri == "file:///repo/c.ts"
        ));
        assert!(matches!(
            &edit.document_changes[3],
            LspDocumentChange::RenameFile { old_uri, new_uri }
                if old_uri.ends_with("old.ts") && new_uri.ends_with("new.ts")
        ));
        assert!(matches!(
            &edit.document_changes[4],
            LspDocumentChange::DeleteFile { uri } if uri.ends_with("dead.ts")
        ));
    }

    #[test]
    fn parses_prepare_rename_and_code_actions_without_losing_resolve_data() {
        assert_eq!(
            parse_prepare_rename_result(Some(&json!({
                "range": {
                    "start": { "line": 1, "character": 2 },
                    "end": { "line": 1, "character": 6 }
                },
                "placeholder": "item"
            }))),
            (
                true,
                Some(LspRange {
                    start: LspPosition {
                        line: 1,
                        character_utf16: 2,
                    },
                    end: LspPosition {
                        line: 1,
                        character_utf16: 6,
                    },
                }),
                Some("item".to_string()),
            )
        );
        assert_eq!(
            parse_prepare_rename_result(Some(&json!({ "defaultBehavior": true }))),
            (true, None, None)
        );
        assert_eq!(
            parse_prepare_rename_result(Some(&Value::Null)),
            (false, None, None)
        );

        let actions = parse_code_actions(Some(&json!([
            {
                "title": "Add import",
                "kind": "quickfix",
                "isPreferred": true,
                "data": { "token": 17 }
            },
            {
                "title": "Organize imports",
                "command": "source.organizeImports",
                "arguments": [{ "uri": "file:///repo/main.ts" }]
            }
        ])))
        .expect("code actions");
        assert_eq!(actions.len(), 2);
        assert!(actions[0].is_preferred);
        assert_eq!(actions[0].data, Some(json!({ "token": 17 })));
        assert_eq!(actions[0].raw["data"]["token"], 17);
        assert_eq!(
            actions[1]
                .command
                .as_ref()
                .map(|command| command.command.as_str()),
            Some("source.organizeImports")
        );
    }

    #[test]
    fn formatting_requests_use_options_ranges_and_parse_results() {
        let capabilities = LspServerCapabilitySummary {
            document_formatting: true,
            range_formatting: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let uri = "file:///repo/main.ts".to_string();
        worker.handle_initialized_command(LspClientCommand::RequestDocumentFormatting {
            uri: uri.clone(),
            generation: 71,
            request_token: Some(77),
            tab_size: 4,
            insert_spaces: true,
        });
        worker.handle_initialized_command(LspClientCommand::RequestRangeFormatting {
            uri: uri.clone(),
            range: LspRange {
                start: LspPosition {
                    line: 2,
                    character_utf16: 1,
                },
                end: LspPosition {
                    line: 4,
                    character_utf16: 3,
                },
            },
            generation: 72,
            tab_size: 2,
            insert_spaces: false,
        });

        let messages = wire.messages();
        assert_eq!(messages[0]["method"], "textDocument/formatting");
        assert_eq!(messages[0]["params"]["options"]["tabSize"], 4);
        assert_eq!(messages[0]["params"]["options"]["insertSpaces"], true);
        assert_eq!(messages[1]["method"], "textDocument/rangeFormatting");
        assert_eq!(messages[1]["params"]["range"]["start"]["line"], 2);
        assert_eq!(messages[1]["params"]["range"]["end"]["character"], 3);
        assert_eq!(messages[1]["params"]["options"]["insertSpaces"], false);

        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": messages[0]["id"],
            "result": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 4 }
                },
                "newText": "let value = 1;"
            }]
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::DocumentFormattingResult { context, edits, .. }
                if context.generation == 71
                    && context.request_token == Some(77)
                    && edits[0].new_text == "let value = 1;"
        ));

        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": messages[1]["id"],
            "result": [
                {
                    "range": {
                        "start": { "line": 2, "character": 1 },
                        "end": { "line": 2, "character": 2 }
                    },
                    "newText": "valid-but-must-not-be-partially-applied"
                },
                { "newText": "missing range" }
            ]
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::RequestFailed { context, method, message, .. }
                if context.generation == 72
                    && context.range == Some(LspRange {
                        start: LspPosition { line: 2, character_utf16: 1 },
                        end: LspPosition { line: 4, character_utf16: 3 },
                    })
                    && method == "textDocument/rangeFormatting"
                    && message.contains("invalid edit #1")
        ));
    }

    #[test]
    fn parses_completion_array_and_insert_replace_edit() {
        let result = json!([{
            "label": "hello",
            "textEdit": {
                "insert": {
                    "start": { "line": 1, "character": 3 },
                    "end": { "line": 1, "character": 3 }
                },
                "replace": {
                    "start": { "line": 1, "character": 3 },
                    "end": { "line": 1, "character": 8 }
                },
                "newText": "hello"
            }
        }]);
        let completion = parse_completion_result(Some(&result));
        assert!(!completion.is_incomplete);
        let item = &completion.items[0];
        assert_eq!(
            item.insert_range.expect("insert range").end.character_utf16,
            3
        );
        assert_eq!(
            item.text_edit
                .as_ref()
                .expect("replace edit")
                .range
                .end
                .character_utf16,
            8
        );
    }

    #[test]
    fn parses_signature_help_with_string_and_offset_parameter_labels() {
        let value = json!({
            "signatures": [{
                "label": "map(value, callback)",
                "documentation": "Maps a value.",
                "parameters": [
                    { "label": "value", "documentation": "The input." },
                    { "label": [11, 19], "documentation": { "kind": "markdown", "value": "A function." } }
                ],
                "activeParameter": 1
            }],
            "activeSignature": 0,
            "activeParameter": 1
        });
        let help = parse_signature_help(&value).expect("signature help");
        assert_eq!(help.active_signature, Some(0));
        assert_eq!(help.active_parameter, Some(1));
        assert_eq!(help.signatures.len(), 1);
        assert_eq!(help.signatures[0].label, "map(value, callback)");
        assert_eq!(
            help.signatures[0].documentation.as_deref(),
            Some("Maps a value.")
        );
        assert_eq!(help.signatures[0].active_parameter, Some(1));
        assert_eq!(
            help.signatures[0].parameters[0].label,
            LspParameterLabel::Simple("value".to_string())
        );
        assert_eq!(
            help.signatures[0].parameters[1].label,
            LspParameterLabel::LabelOffsets { start: 11, end: 19 }
        );
        assert_eq!(
            help.signatures[0].parameters[1].documentation.as_deref(),
            Some("A function.")
        );
        assert!(parse_signature_help(&Value::Null).is_none());
    }

    #[test]
    fn location_link_uses_target_selection_range() {
        let value = json!({
            "targetUri": "file:///tmp/definition.rs",
            "targetRange": {
                "start": { "line": 10, "character": 1 },
                "end": { "line": 12, "character": 1 }
            },
            "targetSelectionRange": {
                "start": { "line": 11, "character": 5 },
                "end": { "line": 11, "character": 9 }
            }
        });
        let location = parse_location(&value).expect("location link");
        assert_eq!(location.uri, "file:///tmp/definition.rs");
        assert_eq!(location.line, 11);
        assert_eq!(location.character_utf16, 5);
    }

    #[test]
    fn response_events_preserve_request_id_document_and_position() {
        let (mut worker, event_rx) = worker_for_test();
        worker.pending.insert(
            42,
            PendingRequest {
                kind: PendingRequestKind::Completion,
                context: LspRequestContext::document_position("file:///repo/main.ts", 9, 4, 7),
                completion_candidate_id: None,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        );
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{ "label": "answer", "insertText": "answer" }]
        }));

        match event_rx.try_recv().expect("completion event") {
            LspClientEvent::CompletionResult {
                request_id,
                context,
                completion,
            } => {
                assert_eq!(request_id, 42);
                assert_eq!(context.uri.as_deref(), Some("file:///repo/main.ts"));
                assert_eq!(context.generation, 9);
                assert_eq!(context.line, Some(4));
                assert_eq!(context.character_utf16, Some(7));
                assert_eq!(completion.items[0].label, "answer");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn completion_resolve_preserves_candidate_and_position_without_leaking_editor_metadata() {
        let capabilities = LspServerCapabilitySummary {
            completion: true,
            completion_resolve: true,
            ..LspServerCapabilitySummary::default()
        };
        let (mut worker, event_rx, wire) = initialized_worker_for_test(capabilities);
        let context = LspCompletionContext {
            uri: "file:///repo/main.ts".to_string(),
            generation: 12,
            line: 3,
            character_utf16: 9,
        };
        worker.handle_initialized_command(LspClientCommand::RequestCompletionResolve {
            item: Box::new(LspCompletionItem {
                candidate_id: 77,
                label: "answer".to_string(),
                raw: json!({ "label": "answer", "data": { "token": 4 } }),
                ..LspCompletionItem::default()
            }),
            context: context.clone(),
        });

        let messages = wire.messages();
        assert_eq!(messages[0]["method"], "completionItem/resolve");
        assert_eq!(
            messages[0]["params"],
            json!({ "label": "answer", "data": { "token": 4 } })
        );
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "label": "answer",
                "detail": "resolved detail",
                "data": { "token": 4 }
            }
        }));

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::CompletionResolveResult {
                candidate_id: 77,
                context: request_context,
                item,
                ..
            } if request_context
                == LspRequestContext::document_position(
                    context.uri,
                    context.generation,
                    context.line,
                    context.character_utf16,
                ) && item.detail.as_deref() == Some("resolved detail")
        ));
    }

    #[test]
    fn initialize_response_is_saved_and_emitted_with_started_event() {
        let (mut worker, event_rx) = worker_for_test();
        worker.pending.insert(
            1,
            PendingRequest {
                kind: PendingRequestKind::Initialize,
                context: LspRequestContext::default(),
                completion_candidate_id: None,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        );
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "serverInfo": { "name": "typed-ls" },
                "capabilities": {
                    "completionProvider": { "resolveProvider": true },
                    "signatureHelpProvider": true
                }
            }
        }));

        assert!(worker.initialized);
        let saved = worker
            .server_capabilities
            .as_ref()
            .expect("saved server capabilities");
        assert_eq!(saved.server_name.as_deref(), Some("typed-ls"));
        assert!(saved.completion);
        assert!(saved.completion_resolve);
        assert!(saved.signature_help);
        match event_rx.try_recv().expect("started event") {
            LspClientEvent::Started { capabilities } => assert_eq!(capabilities, saved.clone()),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn request_errors_preserve_context_and_method() {
        let (mut worker, event_rx) = worker_for_test();
        worker.pending.insert(
            7,
            PendingRequest {
                kind: PendingRequestKind::SignatureHelp,
                context: LspRequestContext::document("file:///repo/Main.java", 3),
                completion_candidate_id: None,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        );
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "error": { "code": -32602, "message": "bad position" }
        }));

        match event_rx.try_recv().expect("failure event") {
            LspClientEvent::RequestFailed {
                request_id,
                context,
                method,
                message,
                ..
            } => {
                assert_eq!(request_id, 7);
                assert_eq!(context.uri.as_deref(), Some("file:///repo/Main.java"));
                assert_eq!(context.generation, 3);
                assert_eq!(method, "textDocument/signatureHelp");
                assert_eq!(message, "bad position");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn server_notifications_are_forwarded_as_typed_events() {
        let (mut worker, event_rx) = worker_for_test();
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": { "type": 4, "message": "indexing" }
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": 2, "message": "configuration warning" }
        }));
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "method": "$/progress",
            "params": {
                "token": "build-1",
                "value": { "kind": "report", "percentage": 50 }
            }
        }));

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::LogMessage {
                message_type: Some(LspMessageType::Log),
                message
            } if message == "indexing"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::ShowMessage {
                message_type: Some(LspMessageType::Warning),
                message
            } if message == "configuration warning"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Progress {
                token: LspProgressToken::String(token),
                value
            } if token == "build-1" && value["percentage"] == 50
        ));
    }

    #[test]
    fn json_rpc_framing_round_trips_multiple_messages_and_header_case() {
        let first = json!({ "jsonrpc": "2.0", "id": 1, "result": "日本語" });
        let second = json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
        let mut wire = Vec::new();
        write_json_rpc(&mut wire, &first).expect("first frame");
        write_json_rpc(&mut wire, &second).expect("second frame");
        let wire_text = String::from_utf8(wire).expect("utf8 wire");
        let wire_text = wire_text.replacen("Content-Length", "content-length", 1);

        let (tx, rx) = mpsc::channel();
        read_lsp_messages(Cursor::new(wire_text.into_bytes()), tx);
        let messages: Vec<Value> = rx.into_iter().collect();
        assert_eq!(messages, vec![first, second]);
    }

    #[test]
    fn initialize_error_clears_queued_work_and_emits_stopped() {
        let (mut worker, event_rx) = worker_for_test();
        worker
            .queued_until_initialized
            .push(LspClientCommand::DidClose {
                uri: "file:///repo/stale.rs".to_string(),
            });
        worker.pending.insert(
            1,
            PendingRequest {
                kind: PendingRequestKind::Initialize,
                context: LspRequestContext::default(),
                completion_candidate_id: None,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        );
        worker.handle_incoming(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32603, "message": "initialization failed" }
        }));

        assert!(worker.queued_until_initialized.is_empty());
        assert!(!worker.initialized);
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Error(message) if message.contains("initialize")
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Stopped
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unexpected_child_exit_is_reported_and_runtime_is_cleared() {
        let (mut worker, event_rx) = worker_for_test();
        worker.child = Some(
            Command::new("sh")
                .args(["-c", "exit 7"])
                .spawn()
                .expect("spawn child"),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while worker
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
            .is_none()
        {
            assert!(std::time::Instant::now() < deadline, "child did not exit");
            std::thread::yield_now();
        }
        worker.check_process_exit();

        assert!(worker.child.is_none());
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Error(message) if message.contains("exited unexpectedly")
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            LspClientEvent::Stopped
        ));
    }

    #[test]
    fn path_uri_round_trip() {
        let path = std::env::current_dir().expect("cwd");
        let uri = path_to_file_uri(&path).expect("uri");
        let round_trip = file_uri_to_path(&uri).expect("path");
        assert_eq!(round_trip, path.canonicalize().expect("canonical"));
    }

    #[test]
    fn path_uri_supports_a_file_that_does_not_exist_yet() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("new/nested/Main.java");
        let uri = path_to_file_uri(&path).expect("uri for new file");
        let round_trip = file_uri_to_path(&uri).expect("file path");
        assert_eq!(
            round_trip,
            tmp.path()
                .canonicalize()
                .unwrap()
                .join("new/nested/Main.java")
        );
    }

    #[cfg(unix)]
    #[test]
    fn start_process_does_not_append_server_arg_when_args_empty() {
        let tmp = tempdir().expect("tempdir");
        let script_path = tmp.path().join("dump_args.sh");
        let args_path = tmp.path().join("args.txt");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
                args_path.display()
            ),
        )
        .expect("write script");
        let mut perms = fs::metadata(&script_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");

        let (_command_tx, command_rx) = mpsc::channel();
        let (event_tx, _event_rx) = mpsc::channel();
        let mut worker = LspClientWorker::new(command_rx, event_tx);
        worker.start_process(
            tmp.path(),
            script_path.to_str().expect("script utf8 path"),
            &[],
            &HashMap::new(),
            Value::Null,
            20,
        );
        std::thread::sleep(Duration::from_millis(50));
        worker.stop_process();

        let args = fs::read_to_string(&args_path).unwrap_or_default();
        assert!(
            args.trim().is_empty(),
            "expected no extra args, got: {:?}",
            args
        );
    }
}
