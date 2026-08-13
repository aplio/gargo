use crossterm::event::{KeyCode, KeyEvent};

use crate::core::lsp_types::{LspCodeActionSelection, LspDocumentLinkSelection, LspRenamePrompt};
use crate::ui::framework::cell::CellStyle;
use crate::ui::framework::surface::Surface;
use crate::ui::text::{display_width, truncate_to_width};
use crate::ui::text_input::TextInput;

pub enum LspRenameKeyResult {
    Consumed,
    Close,
    Submit {
        prompt: Box<LspRenamePrompt>,
        new_name: String,
    },
}

pub struct LspRenamePopup {
    prompt: LspRenamePrompt,
    input: TextInput,
}

impl LspRenamePopup {
    pub fn new(prompt: LspRenamePrompt) -> Self {
        Self {
            input: TextInput::with_text(&prompt.placeholder),
            prompt,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> LspRenameKeyResult {
        match key.code {
            KeyCode::Esc => LspRenameKeyResult::Close,
            KeyCode::Enter => {
                let new_name = self.input.text.trim().to_string();
                if new_name.is_empty() {
                    LspRenameKeyResult::Consumed
                } else {
                    LspRenameKeyResult::Submit {
                        prompt: Box::new(self.prompt.clone()),
                        new_name,
                    }
                }
            }
            KeyCode::Left => {
                self.input.move_left();
                LspRenameKeyResult::Consumed
            }
            KeyCode::Right => {
                self.input.move_right();
                LspRenameKeyResult::Consumed
            }
            KeyCode::Home => {
                self.input.move_start();
                LspRenameKeyResult::Consumed
            }
            KeyCode::End => {
                self.input.move_end();
                LspRenameKeyResult::Consumed
            }
            KeyCode::Backspace => {
                let _ = self.input.backspace();
                LspRenameKeyResult::Consumed
            }
            KeyCode::Delete => {
                self.input.move_right();
                let _ = self.input.backspace();
                LspRenameKeyResult::Consumed
            }
            KeyCode::Char(character) => {
                self.input.insert_char(character);
                LspRenameKeyResult::Consumed
            }
            _ => LspRenameKeyResult::Consumed,
        }
    }

    pub fn render_overlay(&self, surface: &mut Surface) -> Option<(u16, u16)> {
        if surface.width < 4 || surface.height < 3 {
            return None;
        }
        let width = surface.width.saturating_sub(2).min(64);
        let x = surface.width.saturating_sub(width) / 2;
        let y = surface.height.saturating_sub(3) / 2;
        let style = CellStyle {
            reverse: true,
            ..CellStyle::default()
        };
        for row in y..y + 3 {
            surface.fill_region(x, row, width, ' ', &style);
        }
        surface.put_str(x + 1, y, " Rename symbol ", &style);
        let available = width.saturating_sub(2);
        surface.put_str(
            x + 1,
            y + 1,
            truncate_to_width(&self.input.text, available).0,
            &style,
        );
        let before = &self.input.text[..self.input.byte_index_at_cursor()];
        Some((
            (x + 1 + display_width(before).min(available)) as u16,
            (y + 1) as u16,
        ))
    }
}

pub enum LspCodeActionKeyResult {
    Consumed,
    Close,
    Select(Box<LspCodeActionSelection>),
}

pub struct LspCodeActionPopup {
    actions: Vec<LspCodeActionSelection>,
    selected: usize,
}

impl LspCodeActionPopup {
    pub fn new(actions: Vec<LspCodeActionSelection>) -> Option<Self> {
        (!actions.is_empty()).then_some(Self {
            actions,
            selected: 0,
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> LspCodeActionKeyResult {
        match key.code {
            KeyCode::Esc => LspCodeActionKeyResult::Close,
            KeyCode::Up | KeyCode::BackTab => {
                self.selected = self
                    .selected
                    .checked_sub(1)
                    .unwrap_or(self.actions.len() - 1);
                LspCodeActionKeyResult::Consumed
            }
            KeyCode::Down | KeyCode::Tab => {
                self.selected = (self.selected + 1) % self.actions.len();
                LspCodeActionKeyResult::Consumed
            }
            KeyCode::Enter => {
                LspCodeActionKeyResult::Select(Box::new(self.actions[self.selected].clone()))
            }
            _ => LspCodeActionKeyResult::Consumed,
        }
    }

    pub fn render_overlay(&self, surface: &mut Surface) {
        if surface.width < 4 || surface.height < 3 {
            return;
        }
        let visible = self
            .actions
            .len()
            .min(10)
            .min(surface.height.saturating_sub(2));
        let desired_width = self
            .actions
            .iter()
            .take(visible)
            .map(|selection| display_width(&selection.action.title) + 5)
            .max()
            .unwrap_or(24)
            .max(24);
        let width = desired_width.min(surface.width.saturating_sub(2));
        let height = visible + 2;
        let x = surface.width.saturating_sub(width) / 2;
        let y = surface.height.saturating_sub(height) / 2;
        let normal = CellStyle::default();
        let selected = CellStyle {
            reverse: true,
            ..CellStyle::default()
        };
        for row in y..y + height {
            surface.fill_region(x, row, width, ' ', &normal);
        }
        surface.put_str(x + 1, y, " Code actions ", &normal);
        for (index, selection) in self.actions.iter().take(visible).enumerate() {
            let style = if index == self.selected {
                &selected
            } else {
                &normal
            };
            let preferred = if selection.action.is_preferred {
                "★ "
            } else {
                "  "
            };
            let disabled = if selection.action.disabled_reason.is_some() {
                " ×"
            } else {
                ""
            };
            let label = format!("{preferred}{}{disabled}", selection.action.title);
            surface.fill_region(x, y + 1 + index, width, ' ', style);
            surface.put_str(
                x + 1,
                y + 1 + index,
                truncate_to_width(&label, width.saturating_sub(2)).0,
                style,
            );
        }
    }
}

pub enum LspDocumentLinkKeyResult {
    Consumed,
    Close,
    Select(Box<LspDocumentLinkSelection>),
}

pub struct LspDocumentLinkPopup {
    links: Vec<LspDocumentLinkSelection>,
    selected: usize,
}

impl LspDocumentLinkPopup {
    pub fn new(links: Vec<LspDocumentLinkSelection>) -> Option<Self> {
        (!links.is_empty()).then_some(Self { links, selected: 0 })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> LspDocumentLinkKeyResult {
        match key.code {
            KeyCode::Esc => LspDocumentLinkKeyResult::Close,
            KeyCode::Up | KeyCode::BackTab => {
                self.selected = self.selected.checked_sub(1).unwrap_or(self.links.len() - 1);
                LspDocumentLinkKeyResult::Consumed
            }
            KeyCode::Down | KeyCode::Tab => {
                self.selected = (self.selected + 1) % self.links.len();
                LspDocumentLinkKeyResult::Consumed
            }
            KeyCode::Enter => {
                LspDocumentLinkKeyResult::Select(Box::new(self.links[self.selected].clone()))
            }
            _ => LspDocumentLinkKeyResult::Consumed,
        }
    }

    fn label(selection: &LspDocumentLinkSelection) -> String {
        let link = &selection.link;
        match (&link.tooltip, &link.target) {
            (Some(tooltip), Some(target)) if tooltip != target => format!("{tooltip} — {target}"),
            (Some(tooltip), _) => tooltip.clone(),
            (_, Some(target)) => target.clone(),
            (None, None) => format!(
                "Unresolved link at {}:{}",
                link.range.start.line + 1,
                link.range.start.character_utf16 + 1
            ),
        }
    }

    pub fn render_overlay(&self, surface: &mut Surface) {
        if surface.width < 4 || surface.height < 3 {
            return;
        }
        let visible = self
            .links
            .len()
            .min(10)
            .min(surface.height.saturating_sub(2));
        let desired_width = self
            .links
            .iter()
            .take(visible)
            .map(|selection| display_width(&Self::label(selection)) + 2)
            .max()
            .unwrap_or(24)
            .max(24);
        let width = desired_width.min(surface.width.saturating_sub(2));
        let height = visible + 2;
        let x = surface.width.saturating_sub(width) / 2;
        let y = surface.height.saturating_sub(height) / 2;
        let normal = CellStyle::default();
        let selected = CellStyle {
            reverse: true,
            ..CellStyle::default()
        };
        for row in y..y + height {
            surface.fill_region(x, row, width, ' ', &normal);
        }
        surface.put_str(x + 1, y, " Document links ", &normal);
        for (index, selection) in self.links.iter().take(visible).enumerate() {
            let style = if index == self.selected {
                &selected
            } else {
                &normal
            };
            surface.fill_region(x, y + 1 + index, width, ' ', style);
            surface.put_str(
                x + 1,
                y + 1 + index,
                truncate_to_width(&Self::label(selection), width.saturating_sub(2)).0,
                style,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyEvent, KeyModifiers};

    use super::*;
    use crate::core::lsp_types::{
        LspCodeAction, LspDocumentLink, LspRange, LspRequestContext, LspServerInstanceId,
    };

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn selection(title: &str) -> LspCodeActionSelection {
        LspCodeActionSelection {
            server: LspServerInstanceId {
                definition_index: 0,
                root: "/workspace".into(),
            },
            context: LspRequestContext::document("file:///workspace/main.ts", 3),
            action: LspCodeAction {
                title: title.to_string(),
                ..LspCodeAction::default()
            },
        }
    }

    #[test]
    fn rename_popup_edits_and_submits_the_new_name() {
        let mut popup = LspRenamePopup::new(LspRenamePrompt {
            server: LspServerInstanceId {
                definition_index: 0,
                root: "/workspace".into(),
            },
            context: LspRequestContext::document("file:///workspace/main.ts", 3),
            range: None,
            placeholder: "old".to_string(),
        });
        popup.handle_key(key(KeyCode::End));
        popup.handle_key(key(KeyCode::Char('2')));
        assert!(matches!(
            popup.handle_key(key(KeyCode::Enter)),
            LspRenameKeyResult::Submit { new_name, .. } if new_name == "old2"
        ));
    }

    #[test]
    fn code_action_popup_moves_and_returns_the_selected_action() {
        let mut popup =
            LspCodeActionPopup::new(vec![selection("first"), selection("second")]).expect("popup");
        assert!(matches!(
            popup.handle_key(key(KeyCode::Down)),
            LspCodeActionKeyResult::Consumed
        ));
        assert!(matches!(
            popup.handle_key(key(KeyCode::Enter)),
            LspCodeActionKeyResult::Select(selection)
                if selection.action.title == "second"
        ));
    }

    #[test]
    fn document_link_popup_moves_and_returns_only_an_explicit_selection() {
        let link = |target: &str| LspDocumentLinkSelection {
            server: LspServerInstanceId {
                definition_index: 0,
                root: "/workspace".into(),
            },
            context: LspRequestContext::document("file:///workspace/main.ts", 3),
            link: LspDocumentLink {
                range: LspRange::default(),
                target: Some(target.to_string()),
                tooltip: None,
                raw: serde_json::json!({ "target": target }),
            },
        };
        let mut popup = LspDocumentLinkPopup::new(vec![
            link("https://one.example"),
            link("https://two.example"),
        ])
        .expect("popup");
        assert!(matches!(
            popup.handle_key(key(KeyCode::Down)),
            LspDocumentLinkKeyResult::Consumed
        ));
        assert!(matches!(
            popup.handle_key(key(KeyCode::Enter)),
            LspDocumentLinkKeyResult::Select(selection)
                if selection.link.target.as_deref() == Some("https://two.example")
        ));
    }
}
