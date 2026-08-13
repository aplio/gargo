use super::*;

impl Editor {
    fn normalize_file_path_key(path: &std::path::Path) -> Option<String> {
        if let Ok(canon) = path.canonicalize() {
            return Some(canon.to_string_lossy().to_string());
        }
        Some(path.to_string_lossy().to_string())
    }

    fn active_file_key(&self) -> Option<String> {
        let path = self.documents[self.active_index].file_path.as_ref()?;
        Self::normalize_file_path_key(path)
    }

    pub fn set_lsp_diagnostics_for_path(
        &mut self,
        path: &std::path::Path,
        version: Option<i64>,
        diagnostics: Vec<LspDiagnostic>,
    ) {
        let Some(path_key) = Self::normalize_file_path_key(path) else {
            return;
        };
        let mut line_severity: std::collections::HashMap<usize, LspSeverity> =
            std::collections::HashMap::new();
        for diagnostic in &diagnostics {
            let severity = diagnostic.severity;
            let end_line = if diagnostic.range.end.line > diagnostic.range.start.line
                && diagnostic.range.end.character_utf16 == 0
            {
                diagnostic.range.end.line.saturating_sub(1)
            } else {
                diagnostic.range.end.line
            };
            for line in diagnostic.range.start.line..=end_line.max(diagnostic.range.start.line) {
                match line_severity.get(&line).copied() {
                    Some(existing) if existing.rank() >= severity.rank() => {}
                    _ => {
                        line_severity.insert(line, severity);
                    }
                }
            }
        }

        self.diagnostics_by_path.insert(
            path_key,
            FileDiagnostics {
                version,
                diagnostics,
                line_severity,
            },
        );
    }

    pub fn clear_lsp_diagnostics_for_path(&mut self, path: &std::path::Path) {
        if let Some(path_key) = Self::normalize_file_path_key(path) {
            self.diagnostics_by_path.remove(&path_key);
        }
    }

    pub fn active_diagnostic_severity_by_line(
        &self,
    ) -> Option<&std::collections::HashMap<usize, LspSeverity>> {
        let key = self.active_file_key()?;
        self.diagnostics_by_path.get(&key).map(|d| &d.line_severity)
    }

    pub fn lsp_diagnostic_severity_by_line_for_path(
        &self,
        path: &std::path::Path,
    ) -> Option<&std::collections::HashMap<usize, LspSeverity>> {
        let key = Self::normalize_file_path_key(path)?;
        self.diagnostics_by_path.get(&key).map(|d| &d.line_severity)
    }

    pub fn active_line_diagnostic_message(&self) -> Option<String> {
        let key = self.active_file_key()?;
        let diagnostics = self.diagnostics_by_path.get(&key)?;
        let document = self.active_buffer();
        let (line, character_utf16) = document.cursor_position_utf16();
        diagnostics
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic_contains_position(diagnostic, line, character_utf16))
            .max_by_key(|diagnostic| diagnostic.severity.rank())
            .or_else(|| {
                diagnostics
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.range.start.line == line as usize)
                    .max_by_key(|diagnostic| diagnostic.severity.rank())
            })
            .map(LspDiagnostic::display_message)
    }

    pub fn active_lsp_diagnostics(&self) -> Option<&[LspDiagnostic]> {
        let key = self.active_file_key()?;
        self.diagnostics_by_path
            .get(&key)
            .map(|diagnostics| diagnostics.diagnostics.as_slice())
    }

    pub fn lsp_diagnostics_for_path(
        &self,
        path: &std::path::Path,
    ) -> Option<(Option<i64>, &[LspDiagnostic])> {
        let key = Self::normalize_file_path_key(path)?;
        self.diagnostics_by_path
            .get(&key)
            .map(|diagnostics| (diagnostics.version, diagnostics.diagnostics.as_slice()))
    }

    pub fn all_lsp_diagnostics(&self) -> Vec<(std::path::PathBuf, &LspDiagnostic)> {
        let mut diagnostics = Vec::new();
        for (path, file_diagnostics) in &self.diagnostics_by_path {
            let path = std::path::PathBuf::from(path);
            diagnostics.extend(
                file_diagnostics
                    .diagnostics
                    .iter()
                    .map(|diagnostic| (path.clone(), diagnostic)),
            );
        }
        diagnostics
    }
}

fn diagnostic_contains_position(
    diagnostic: &LspDiagnostic,
    line: u32,
    character_utf16: u32,
) -> bool {
    let line = line as usize;
    let character_utf16 = character_utf16 as usize;
    let start = diagnostic.range.start;
    let end = diagnostic.range.end;
    let after_start =
        line > start.line || (line == start.line && character_utf16 >= start.character_utf16);
    let before_end = line < end.line || (line == end.line && character_utf16 < end.character_utf16);
    after_start
        && (before_end
            || (start == end && line == start.line && character_utf16 == start.character_utf16))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lsp_types::{
        LspDiagnosticCode, LspDiagnosticRelatedInformation, LspDiagnosticTag, LspPosition, LspRange,
    };
    use std::fs;
    use tempfile::tempdir;

    fn diagnostic(range: LspRange, severity: LspSeverity, message: &str) -> LspDiagnostic {
        LspDiagnostic {
            range,
            message: message.to_string(),
            severity,
            code: Some(LspDiagnosticCode::String("E100".to_string())),
            code_description_href: Some("https://example.test/E100".to_string()),
            source: Some("test-ls".to_string()),
            tags: vec![LspDiagnosticTag::Deprecated],
            related_information: vec![LspDiagnosticRelatedInformation {
                uri: "file:///workspace/related.rs".to_string(),
                range: LspRange::default(),
                message: "declared here".to_string(),
            }],
            data: Some(serde_json::json!({"fix": 1})),
            server_id: Some("server-one".to_string()),
        }
    }

    #[test]
    fn stores_full_diagnostics_and_indexes_every_covered_line() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "zero\none\ntwo\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let value = diagnostic(
            LspRange {
                start: LspPosition {
                    line: 0,
                    character_utf16: 2,
                },
                end: LspPosition {
                    line: 2,
                    character_utf16: 1,
                },
            },
            LspSeverity::Error,
            "multi-line failure",
        );

        editor.set_lsp_diagnostics_for_path(&path, Some(7), vec![value.clone()]);

        let severity = editor.active_diagnostic_severity_by_line().unwrap();
        assert_eq!(severity.get(&0), Some(&LspSeverity::Error));
        assert_eq!(severity.get(&1), Some(&LspSeverity::Error));
        assert_eq!(severity.get(&2), Some(&LspSeverity::Error));
        let (version, stored) = editor.lsp_diagnostics_for_path(&path).unwrap();
        assert_eq!(version, Some(7));
        assert_eq!(stored, [value]);
        assert!(
            editor
                .active_line_diagnostic_message()
                .unwrap()
                .contains("test-ls[E100]")
        );
    }

    #[test]
    fn an_end_at_column_zero_does_not_mark_the_following_line() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "zero\none\ntwo\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.set_lsp_diagnostics_for_path(
            &path,
            None,
            vec![diagnostic(
                LspRange {
                    start: LspPosition {
                        line: 0,
                        character_utf16: 1,
                    },
                    end: LspPosition {
                        line: 2,
                        character_utf16: 0,
                    },
                },
                LspSeverity::Warning,
                "range",
            )],
        );
        let severity = editor.active_diagnostic_severity_by_line().unwrap();
        assert!(severity.contains_key(&0));
        assert!(severity.contains_key(&1));
        assert!(!severity.contains_key(&2));
    }
}
