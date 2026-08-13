use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::core::lsp_types::{LspParameterLabel, LspSignatureHelp};
use crate::syntax::theme::Theme;
use crate::ui::framework::cell::CellStyle;
use crate::ui::framework::surface::Surface;
use crate::ui::text::{display_width, truncate_to_width};

const MAX_CONTENT_WIDTH: usize = 68;
const MAX_VISIBLE_LINES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspDocumentationKeyResult {
    Ignored,
    Consumed,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentationLine {
    text: String,
    active_chars: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LspDocumentationKind {
    Hover,
    Signature,
}

impl DocumentationLine {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            active_chars: None,
        }
    }
}

/// Cursor-anchored hover/signature documentation. Markdown is intentionally
/// kept readable as plain terminal text (including fenced-code contents), so
/// servers can freely return either Markdown or plaintext.
pub struct LspDocumentationPopup {
    kind: LspDocumentationKind,
    title: &'static str,
    lines: Vec<DocumentationLine>,
    scroll: usize,
}

impl LspDocumentationPopup {
    pub fn hover(contents: String) -> Self {
        Self::new(
            LspDocumentationKind::Hover,
            "LSP Hover",
            vec![DocumentationLine::plain(contents)],
        )
    }

    pub fn signature(help: LspSignatureHelp) -> Option<Self> {
        let signature_index = (help.active_signature.unwrap_or(0) as usize)
            .min(help.signatures.len().saturating_sub(1));
        let signature = help.signatures.get(signature_index)?;
        let parameter_index = signature
            .active_parameter
            .or(help.active_parameter)
            .unwrap_or(0) as usize;
        let active_chars = signature
            .parameters
            .get(parameter_index)
            .and_then(|parameter| match &parameter.label {
                LspParameterLabel::Simple(label) => signature.label.find(label).map(|start| {
                    let start = signature.label[..start].chars().count();
                    (start, start + label.chars().count())
                }),
                LspParameterLabel::LabelOffsets { start, end } => Some((
                    utf16_offset_to_char(&signature.label, *start as usize),
                    utf16_offset_to_char(&signature.label, *end as usize),
                )),
            });

        let mut lines = vec![DocumentationLine {
            text: signature.label.clone(),
            active_chars,
        }];
        if let Some(documentation) = signature.documentation.as_deref() {
            lines.push(DocumentationLine::plain(""));
            lines.push(DocumentationLine::plain(documentation));
        }
        if let Some(documentation) = signature
            .parameters
            .get(parameter_index)
            .and_then(|parameter| parameter.documentation.as_deref())
        {
            lines.push(DocumentationLine::plain(""));
            lines.push(DocumentationLine::plain(documentation));
        }
        if help.signatures.len() > 1 {
            lines.push(DocumentationLine::plain(format!(
                "signature {}/{}",
                signature_index + 1,
                help.signatures.len()
            )));
        }
        Some(Self::new(
            LspDocumentationKind::Signature,
            "Signature Help",
            lines,
        ))
    }

    fn new(
        kind: LspDocumentationKind,
        title: &'static str,
        source: Vec<DocumentationLine>,
    ) -> Self {
        let lines = source
            .into_iter()
            .flat_map(wrap_documentation_line)
            .collect();
        Self {
            kind,
            title,
            lines,
            scroll: 0,
        }
    }

    pub fn is_hover(&self) -> bool {
        self.kind == LspDocumentationKind::Hover
    }

    pub fn is_signature(&self) -> bool {
        self.kind == LspDocumentationKind::Signature
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> LspDocumentationKeyResult {
        if key.code == KeyCode::Esc {
            return LspDocumentationKeyResult::Close;
        }
        let step = (MAX_VISIBLE_LINES / 2).max(1);
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('d') => {
                    self.scroll = (self.scroll + step).min(self.lines.len().saturating_sub(1));
                    LspDocumentationKeyResult::Consumed
                }
                KeyCode::Char('u') => {
                    self.scroll = self.scroll.saturating_sub(step);
                    LspDocumentationKeyResult::Consumed
                }
                _ => LspDocumentationKeyResult::Ignored,
            };
        }
        match key.code {
            KeyCode::Down => {
                self.scroll = (self.scroll + 1).min(self.lines.len().saturating_sub(1));
                LspDocumentationKeyResult::Consumed
            }
            KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                LspDocumentationKeyResult::Consumed
            }
            _ => LspDocumentationKeyResult::Ignored,
        }
    }

    pub fn render_overlay(
        &self,
        surface: &mut Surface,
        cursor_x: usize,
        cursor_y: usize,
        theme: &Theme,
    ) {
        if self.lines.is_empty() || surface.width < 2 || surface.height < 2 {
            return;
        }
        let content_width = self
            .lines
            .iter()
            .map(|line| display_width(&line.text))
            .chain(std::iter::once(display_width(self.title)))
            .max()
            .unwrap_or(1)
            .clamp(1, MAX_CONTENT_WIDTH)
            .min(surface.width.saturating_sub(2));
        let visible_lines = self
            .lines
            .len()
            .saturating_sub(self.scroll)
            .min(MAX_VISIBLE_LINES)
            .min(surface.height.saturating_sub(2));
        if content_width == 0 || visible_lines == 0 {
            return;
        }
        let width = content_width + 2;
        let height = visible_lines + 2;
        let x = cursor_x.min(surface.width.saturating_sub(width));
        let y = if cursor_y + height < surface.height {
            cursor_y + 1
        } else {
            cursor_y.saturating_sub(height)
        };
        let base = CellStyle {
            bg: Some(theme.markdown_link_hover_bg()),
            ..CellStyle::default()
        };
        let title_style = CellStyle {
            bg: Some(theme.markdown_link_hover_bg()),
            bold: true,
            ..CellStyle::default()
        };
        let active_style = CellStyle {
            bg: Some(theme.markdown_link_hover_selected_bg()),
            bold: true,
            ..CellStyle::default()
        };
        for row in 0..height {
            surface.fill_region(x, y + row, width, ' ', &base);
        }
        let (title, _) = truncate_to_width(self.title, content_width);
        surface.put_str(x + 1, y, title, &title_style);
        for (row, line) in self
            .lines
            .iter()
            .skip(self.scroll)
            .take(visible_lines)
            .enumerate()
        {
            let (text, _) = truncate_to_width(&line.text, content_width);
            surface.put_str(x + 1, y + row + 1, text, &base);
            if let Some((start, end)) = line.active_chars {
                let prefix: String = line.text.chars().take(start).collect();
                let active: String = line
                    .text
                    .chars()
                    .skip(start)
                    .take(end.saturating_sub(start))
                    .collect();
                let active_x = x + 1 + display_width(&prefix);
                if active_x < x + 1 + content_width {
                    let (active, _) = truncate_to_width(&active, x + 1 + content_width - active_x);
                    surface.put_str(active_x, y + row + 1, active, &active_style);
                }
            }
        }
    }
}

fn utf16_offset_to_char(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (index, character) in text.chars().enumerate() {
        if units >= offset {
            return index;
        }
        units += character.len_utf16();
        if units > offset {
            return index;
        }
    }
    text.chars().count()
}

fn wrap_documentation_line(line: DocumentationLine) -> Vec<DocumentationLine> {
    let mut result = Vec::new();
    for raw in line.text.lines() {
        if raw.is_empty() {
            result.push(DocumentationLine::plain(""));
            continue;
        }
        let mut remaining = raw;
        let mut consumed_chars = 0;
        while !remaining.is_empty() {
            let (visible, _) = truncate_to_width(remaining, MAX_CONTENT_WIDTH);
            let visible = if visible.is_empty() {
                remaining
                    .chars()
                    .next()
                    .map_or("", |ch| &remaining[..ch.len_utf8()])
            } else {
                visible
            };
            let visible_chars = visible.chars().count();
            let active_chars = line.active_chars.and_then(|(start, end)| {
                let row_start = consumed_chars;
                let row_end = consumed_chars + visible_chars;
                (start < row_end && end > row_start).then_some((
                    start.saturating_sub(row_start),
                    end.min(row_end) - row_start,
                ))
            });
            result.push(DocumentationLine {
                text: visible.to_string(),
                active_chars,
            });
            remaining = &remaining[visible.len()..];
            consumed_chars += visible_chars;
        }
    }
    if result.is_empty() {
        result.push(DocumentationLine::plain(""));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lsp_types::{LspParameterInformation, LspSignatureInformation};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn hover_scrolls_and_closes() {
        let mut popup = LspDocumentationPopup::hover((0..20).map(|n| format!("{n}\n")).collect());
        assert_eq!(
            popup.handle_key(key(KeyCode::Down)),
            LspDocumentationKeyResult::Consumed
        );
        assert_eq!(popup.scroll, 1);
        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            LspDocumentationKeyResult::Consumed
        );
        assert!(popup.scroll > 1);
        assert_eq!(
            popup.handle_key(key(KeyCode::Esc)),
            LspDocumentationKeyResult::Close
        );
    }

    #[test]
    fn signature_marks_active_parameter_and_includes_documentation() {
        let popup = LspDocumentationPopup::signature(LspSignatureHelp {
            signatures: vec![LspSignatureInformation {
                label: "map(value, callback)".into(),
                documentation: Some("Maps a value.".into()),
                parameters: vec![LspParameterInformation {
                    label: LspParameterLabel::Simple("value".into()),
                    documentation: Some("The input.".into()),
                }],
                active_parameter: Some(0),
            }],
            active_signature: Some(0),
            active_parameter: Some(0),
        })
        .expect("popup");
        assert_eq!(popup.lines[0].active_chars, Some((4, 9)));
        assert!(popup.lines.iter().any(|line| line.text == "Maps a value."));
        assert!(popup.lines.iter().any(|line| line.text == "The input."));
    }

    #[test]
    fn utf16_parameter_offsets_handle_non_bmp_characters() {
        assert_eq!(utf16_offset_to_char("a😀b", 3), 2);
    }
}
