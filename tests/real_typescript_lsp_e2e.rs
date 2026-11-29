//! Opt-in end-to-end coverage against the real TypeScript language server.
//!
//! This test is ignored by default because the language server is an external
//! dependency. See `tests/README.md` for a workspace-local-free installation
//! and the exact command used to run it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gargo::command::lsp::{LspClientCommand, LspClientEvent, LspClientHandle, path_to_file_uri};
use gargo::core::lsp_types::{LspSeverity, LspTextDocumentSyncKind};
use serde_json::Value;
use tempfile::tempdir;

const SERVER_ENV: &str = "GARGO_TYPESCRIPT_LANGUAGE_SERVER";
const EVENT_TIMEOUT: Duration = Duration::from_secs(45);

fn language_server_command() -> PathBuf {
    let command = std::env::var_os(SERVER_ENV).unwrap_or_else(|| {
        panic!(
            "{SERVER_ENV} must name the typescript-language-server executable; \
             see tests/README.md"
        )
    });
    let command = PathBuf::from(command);
    assert!(
        command.is_file(),
        "{SERVER_ENV} does not point to a file: {}",
        command.display()
    );
    command
}

fn file_uri(path: &Path) -> String {
    path_to_file_uri(path).unwrap_or_else(|| panic!("could not create URI for {}", path.display()))
}

#[test]
#[ignore = "requires a real typescript-language-server; see tests/README.md"]
fn real_typescript_server_handles_react_ids_completion_navigation_and_diagnostics() {
    let server = language_server_command();
    let temp = tempdir().expect("temporary TypeScript workspace");
    let root = temp.path().join("typescript-workspace");
    fs::create_dir_all(&root).expect("create TypeScript workspace");

    fs::write(
        root.join("package.json"),
        r#"{"private":true,"type":"module"}"#,
    )
    .expect("write package.json");
    fs::write(
        root.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "allowJs": true,
    "checkJs": true,
    "jsx": "preserve",
    "module": "NodeNext",
    "moduleResolution": "NodeNext",
    "noEmit": true,
    "strict": true,
    "target": "ES2022"
  },
  "include": ["*.ts", "*.tsx", "*.jsx"]
}"#,
    )
    .expect("write tsconfig.json");

    let definition_path = root.join("math.ts");
    let jsx_path = root.join("Component.jsx");
    let tsx_path = root.join("App.tsx");
    let definition_text = "export const answer = 42;\n";
    let jsx_text = r#"/** @param {string} name */
export function greet(name) {
  return name.toUpperCase();
}

greet(123);
"#;
    // The trailing member access is intentionally incomplete: it gives the
    // server a deterministic member-completion position. The independent
    // string/number mismatch guarantees a real TypeScript diagnostic.
    let tsx_text = r#"import { answer } from "./math.js";

const label = answer.toFixed(2);
const broken: string = 123;
const message = "hello";
message.
"#;
    fs::write(&definition_path, definition_text).expect("write definition file");
    fs::write(&jsx_path, jsx_text).expect("write JSX file");
    fs::write(&tsx_path, tsx_text).expect("write TSX file");

    let definition_uri = file_uri(&definition_path);
    let jsx_uri = file_uri(&jsx_path);
    let tsx_uri = file_uri(&tsx_path);

    let handle = LspClientHandle::new().expect("start Gargo LSP worker");
    handle
        .command_tx
        .send(LspClientCommand::Start {
            project_root: root,
            command: server.to_string_lossy().into_owned(),
            args: vec!["--stdio".to_string()],
            environment: HashMap::new(),
            initialization_options: Value::Null,
            timeout_secs: EVENT_TIMEOUT.as_secs(),
        })
        .expect("send LSP start command");

    let capabilities = loop {
        match handle
            .event_rx
            .recv_timeout(EVENT_TIMEOUT)
            .expect("TypeScript LSP initialize event")
        {
            LspClientEvent::Started { capabilities } => break capabilities,
            LspClientEvent::Error(message) => panic!("TypeScript LSP initialize failed: {message}"),
            _ => {}
        }
    };
    assert!(
        capabilities.open_close,
        "server must support didOpen/didClose"
    );
    assert_ne!(
        capabilities.text_document_sync,
        LspTextDocumentSyncKind::None,
        "server must synchronize open documents"
    );
    assert!(capabilities.completion, "completion capability missing");
    assert!(capabilities.hover, "hover capability missing");
    assert!(capabilities.definition, "definition capability missing");

    // These are the React wire IDs required by LSP/TypeScript. Keeping both in
    // this real-server flow guards the exact values used by didOpen.
    handle
        .command_tx
        .send(LspClientCommand::SyncFull {
            uri: jsx_uri,
            language_id: "javascriptreact".to_string(),
            version: 1,
            text: jsx_text.to_string(),
        })
        .expect("open JSX document");
    handle
        .command_tx
        .send(LspClientCommand::SyncFull {
            uri: tsx_uri.clone(),
            language_id: "typescriptreact".to_string(),
            version: 1,
            text: tsx_text.to_string(),
        })
        .expect("open TSX document");

    handle
        .command_tx
        .send(LspClientCommand::RequestCompletion {
            uri: tsx_uri.clone(),
            line: 5,
            character_utf16: 8,
            generation: 101,
            trigger_kind: Some(2),
            trigger_character: Some(".".to_string()),
        })
        .expect("request member completion");
    handle
        .command_tx
        .send(LspClientCommand::RequestHover {
            uri: tsx_uri.clone(),
            line: 2,
            character_utf16: 16,
            generation: 102,
        })
        .expect("request hover");
    handle
        .command_tx
        .send(LspClientCommand::RequestDefinition {
            uri: tsx_uri.clone(),
            // Ask on the module specifier. TypeScript intentionally resolves
            // a symbol use-site to its local import alias first.
            line: 0,
            character_utf16: 27,
            generation: 103,
        })
        .expect("request definition");

    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut saw_completion = false;
    let mut saw_hover = false;
    let mut saw_definition = false;
    let mut saw_diagnostic = false;
    while !(saw_completion && saw_hover && saw_definition && saw_diagnostic) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out: completion={saw_completion}, hover={saw_hover}, \
             definition={saw_definition}, diagnostics={saw_diagnostic}"
        );
        match handle
            .event_rx
            .recv_timeout(remaining)
            .expect("TypeScript LSP feature event")
        {
            LspClientEvent::CompletionResult {
                context,
                completion,
                ..
            } => {
                assert_eq!(context.uri.as_deref(), Some(tsx_uri.as_str()));
                assert_eq!(context.generation, 101);
                assert!(
                    completion.items.iter().any(|item| {
                        matches!(
                            item.label.as_str(),
                            "charAt" | "includes" | "slice" | "toUpperCase"
                        )
                    }),
                    "expected String member in completion result; labels: {:?}",
                    completion
                        .items
                        .iter()
                        .take(20)
                        .map(|item| item.label.as_str())
                        .collect::<Vec<_>>()
                );
                saw_completion = true;
            }
            LspClientEvent::HoverResult {
                context, contents, ..
            } => {
                assert_eq!(context.uri.as_deref(), Some(tsx_uri.as_str()));
                assert_eq!(context.generation, 102);
                assert!(
                    contents.contains("answer"),
                    "hover did not describe the imported symbol: {contents:?}"
                );
                saw_hover = true;
            }
            LspClientEvent::DefinitionResult {
                context, locations, ..
            } => {
                assert_eq!(context.uri.as_deref(), Some(tsx_uri.as_str()));
                assert_eq!(context.generation, 103);
                assert!(
                    locations
                        .iter()
                        .any(|location| location.uri == definition_uri),
                    "definition did not resolve to math.ts: {locations:?}"
                );
                saw_definition = true;
            }
            LspClientEvent::PublishDiagnostics {
                uri, diagnostics, ..
            } if uri == tsx_uri => {
                if diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.severity == LspSeverity::Error)
                {
                    saw_diagnostic = true;
                }
            }
            LspClientEvent::RequestFailed {
                method, message, ..
            } => panic!("TypeScript LSP request {method} failed: {message}"),
            LspClientEvent::Error(message) => panic!("TypeScript LSP error: {message}"),
            _ => {}
        }
    }

    handle
        .command_tx
        .send(LspClientCommand::Stop)
        .expect("send LSP stop command");
    loop {
        match handle
            .event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("TypeScript LSP stopped event")
        {
            LspClientEvent::Stopped => break,
            LspClientEvent::Error(message) => panic!("TypeScript LSP shutdown failed: {message}"),
            _ => {}
        }
    }
}
