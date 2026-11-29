//! Opt-in integration test against a real Eclipse JDT Language Server.
//!
//! Run with:
//! `cargo test --test java_lsp_e2e -- --ignored --nocapture`
//!
//! The test is ignored by default because JDT LS and a compatible JDK are
//! external tools. See `tests/README.md` for environment overrides.

use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::time::{Duration, Instant};

use gargo::command::lsp::{LspClientCommand, LspClientEvent, LspClientHandle, path_to_file_uri};
use serde_json::Value;
use tempfile::tempdir;

const DEFAULT_TIMEOUT_SECS: u64 = 120;

#[test]
#[ignore = "requires Eclipse JDT LS and Java 21+"]
fn real_jdtls_completes_diagnoses_hovers_and_navigates_java() {
    let timeout_secs = env::var("GARGO_JDTLS_E2E_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .max(1);
    let timeout = Duration::from_secs(timeout_secs);
    let command = env::var("GARGO_JDTLS_COMMAND").unwrap_or_else(|_| "jdtls".to_string());
    assert!(
        executable_exists(&command),
        "JDT LS launcher `{command}` was not found; install JDT LS or set \
         GARGO_JDTLS_COMMAND to its launcher"
    );

    let temp = tempdir().expect("temporary JDT LS fixture");
    let project_root = temp.path().join("java-workspace");
    std::fs::create_dir_all(&project_root).expect("Java project directory");

    // Keep this an unmanaged Java project. The E2E is about the stdio protocol,
    // language features, and Gargo's response parsing; build-tool imports would
    // make the fixture depend on Maven/Gradle repositories and user caches.
    let greeter = r#"public final class Greeter {
    public static String greeting() {
        return "hello";
    }
}
"#;
    let main = r#"public class Main {
    public static void main(String[] args) {
        Greeter.gree
        String message = Greeter.greeting();
        System.out.println(message);
        MissingType broken;
    }
}
"#;
    let greeter_path = project_root.join("Greeter.java");
    let main_path = project_root.join("Main.java");
    std::fs::write(&greeter_path, greeter).expect("Greeter.java fixture");
    std::fs::write(&main_path, main).expect("Main.java fixture");

    let greeter_uri = path_to_file_uri(&greeter_path).expect("Greeter.java URI");
    let main_uri = path_to_file_uri(&main_path).expect("Main.java URI");
    let data_dir = temp.path().join("jdtls-data");
    std::fs::create_dir_all(&data_dir).expect("JDT LS data directory");

    let mut args = configured_args();
    args.push("-data".to_string());
    args.push(data_dir.to_string_lossy().into_owned());

    let mut environment = HashMap::new();
    if let Ok(java_home) = env::var("GARGO_JDTLS_JAVA_HOME") {
        environment.insert("JAVA_HOME".to_string(), java_home);
    }

    let handle = LspClientHandle::new().expect("Gargo LSP client worker");
    handle
        .command_tx
        .send(LspClientCommand::Start {
            project_root: project_root.clone(),
            command: command.clone(),
            args,
            environment,
            initialization_options: Value::Null,
            timeout_secs,
        })
        .expect("start JDT LS");

    let mut server_log = Vec::new();
    let capabilities = wait_for_started(&handle, timeout, &mut server_log);
    assert!(
        capabilities.completion,
        "JDT LS did not advertise completion"
    );
    assert!(capabilities.hover, "JDT LS did not advertise hover");
    assert!(
        capabilities.definition,
        "JDT LS did not advertise definitions"
    );

    handle
        .command_tx
        .send(LspClientCommand::SyncFull {
            uri: greeter_uri.clone(),
            language_id: "java".to_string(),
            version: 1,
            text: greeter.to_string(),
        })
        .expect("open Greeter.java");
    handle
        .command_tx
        .send(LspClientCommand::SyncFull {
            uri: main_uri.clone(),
            language_id: "java".to_string(),
            version: 1,
            text: main.to_string(),
        })
        .expect("open Main.java");

    wait_for_java_diagnostic(&handle, &main_uri, timeout, &mut server_log);

    handle
        .command_tx
        .send(LspClientCommand::RequestCompletion {
            uri: main_uri.clone(),
            line: 2,
            character_utf16: 20,
            generation: 101,
            trigger_kind: Some(1),
            trigger_character: None,
        })
        .expect("request Java completion");
    handle
        .command_tx
        .send(LspClientCommand::RequestHover {
            uri: main_uri.clone(),
            line: 3,
            character_utf16: 26,
            generation: 102,
        })
        .expect("request Java hover");
    handle
        .command_tx
        .send(LspClientCommand::RequestDefinition {
            uri: main_uri.clone(),
            line: 3,
            character_utf16: 26,
            generation: 103,
        })
        .expect("request Java definition");

    wait_for_java_features(&handle, &main_uri, &greeter_uri, timeout, &mut server_log);

    handle
        .command_tx
        .send(LspClientCommand::Stop)
        .expect("stop JDT LS");
    wait_for_stopped(&handle, Duration::from_secs(5), &mut server_log);
}

fn configured_args() -> Vec<String> {
    let Ok(raw) = env::var("GARGO_JDTLS_ARGS_JSON") else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(&raw).unwrap_or_else(|error| {
        panic!("GARGO_JDTLS_ARGS_JSON must be a JSON string array: {error}")
    })
}

fn executable_exists(command: &str) -> bool {
    let path = Path::new(command);
    if path.components().count() > 1 {
        return path.is_file();
    }
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|directory| executable_candidate(&directory, command))
    })
}

fn executable_candidate(directory: &Path, command: &str) -> bool {
    let candidate = directory.join(command);
    if candidate.is_file() {
        return true;
    }
    #[cfg(windows)]
    {
        return env::var_os("PATHEXT").is_some_and(|extensions| {
            extensions
                .to_string_lossy()
                .split(';')
                .any(|extension| directory.join(format!("{command}{extension}")).is_file())
        });
    }
    #[cfg(not(windows))]
    false
}

fn wait_for_started(
    handle: &LspClientHandle,
    timeout: Duration,
    server_log: &mut Vec<String>,
) -> gargo::core::lsp_types::LspServerCapabilitySummary {
    let deadline = Instant::now() + timeout;
    loop {
        let event = recv_until(handle, deadline, "JDT LS initialize", server_log);
        if let LspClientEvent::Started { capabilities } = event {
            eprintln!(
                "JDT LS initialized: {} {}",
                capabilities
                    .server_name
                    .as_deref()
                    .unwrap_or("unknown server"),
                capabilities
                    .server_version
                    .as_deref()
                    .unwrap_or("unknown version")
            );
            return capabilities;
        }
    }
}

fn wait_for_java_diagnostic(
    handle: &LspClientHandle,
    main_uri: &str,
    timeout: Duration,
    server_log: &mut Vec<String>,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let event = recv_until(handle, deadline, "Java diagnostics", server_log);
        if let LspClientEvent::PublishDiagnostics {
            uri, diagnostics, ..
        } = event
            && uri == main_uri
            && diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("MissingType"))
        {
            eprintln!("JDT LS published the expected Java diagnostic");
            return;
        }
    }
}

fn wait_for_java_features(
    handle: &LspClientHandle,
    main_uri: &str,
    greeter_uri: &str,
    timeout: Duration,
    server_log: &mut Vec<String>,
) {
    let deadline = Instant::now() + timeout;
    let mut saw_completion = false;
    let mut saw_hover = false;
    let mut saw_definition = false;
    while !(saw_completion && saw_hover && saw_definition) {
        let event = recv_until(handle, deadline, "Java LSP feature responses", server_log);
        match event {
            LspClientEvent::CompletionResult {
                context,
                completion,
                ..
            } if context.generation == 101 => {
                assert_eq!(context.uri.as_deref(), Some(main_uri));
                assert!(
                    completion
                        .items
                        .iter()
                        .any(|item| item.label.contains("greeting")),
                    "JDT LS completion did not contain `greeting`: {:?}",
                    completion
                        .items
                        .iter()
                        .map(|item| item.label.as_str())
                        .collect::<Vec<_>>()
                );
                eprintln!("JDT LS completion returned `greeting`");
                saw_completion = true;
            }
            LspClientEvent::HoverResult {
                context, contents, ..
            } if context.generation == 102 => {
                assert_eq!(context.uri.as_deref(), Some(main_uri));
                assert!(
                    contents.contains("Greeter"),
                    "JDT LS hover did not describe Greeter: {contents}"
                );
                eprintln!("JDT LS hover described `Greeter`");
                saw_hover = true;
            }
            LspClientEvent::DefinitionResult {
                context, locations, ..
            } if context.generation == 103 => {
                assert_eq!(context.uri.as_deref(), Some(main_uri));
                assert!(
                    locations.iter().any(|location| location.uri == greeter_uri),
                    "JDT LS definition did not target Greeter.java: {locations:?}"
                );
                eprintln!("JDT LS definition resolved to Greeter.java");
                saw_definition = true;
            }
            _ => {}
        }
    }
}

fn wait_for_stopped(handle: &LspClientHandle, timeout: Duration, server_log: &mut Vec<String>) {
    let deadline = Instant::now() + timeout;
    loop {
        let event = recv_until(handle, deadline, "JDT LS shutdown", server_log);
        if matches!(event, LspClientEvent::Stopped) {
            return;
        }
    }
}

fn recv_until(
    handle: &LspClientHandle,
    deadline: Instant,
    description: &str,
    server_log: &mut Vec<String>,
) -> LspClientEvent {
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(
        !remaining.is_zero(),
        "timed out waiting for {description}; recent server messages: {server_log:?}"
    );
    let event = handle.event_rx.recv_timeout(remaining).unwrap_or_else(|error| {
        panic!(
            "timed out waiting for {description}: {error}; recent server messages: {server_log:?}"
        )
    });
    match &event {
        LspClientEvent::LogMessage { message, .. }
        | LspClientEvent::ShowMessage { message, .. } => {
            server_log.push(message.clone());
            if server_log.len() > 12 {
                server_log.remove(0);
            }
        }
        LspClientEvent::RequestFailed {
            method, message, ..
        } if matches!(
            method.as_str(),
            "textDocument/completion" | "textDocument/hover" | "textDocument/definition"
        ) =>
        {
            panic!("JDT LS request `{method}` failed: {message}")
        }
        LspClientEvent::Error(message) => {
            panic!("JDT LS client failed while waiting for {description}: {message}")
        }
        _ => {}
    }
    event
}
