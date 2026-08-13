use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::core::lsp_types::{LspCompletionContext, LspCompletionItem};
use crate::syntax::theme::Theme;
use crate::ui::framework::cell::CellStyle;
use crate::ui::framework::surface::Surface;
use crate::ui::text::{display_width, truncate_to_width};

const MAX_VISIBLE_ITEMS: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum LspCompletionKeyResult {
    Ignored,
    Consumed,
    Close {
        context: LspCompletionContext,
    },
    Apply {
        context: LspCompletionContext,
        item: Box<LspCompletionItem>,
    },
    Resolve {
        context: LspCompletionContext,
        item: Box<LspCompletionItem>,
        accept_after_resolve: bool,
    },
}

pub struct LspCompletionPopup {
    context: LspCompletionContext,
    items: Vec<LspCompletionItem>,
    selected: usize,
}

impl LspCompletionPopup {
    pub fn new(context: LspCompletionContext, items: Vec<LspCompletionItem>) -> Self {
        Self {
            context,
            items,
            selected: 0,
        }
    }

    pub fn set_items(&mut self, context: LspCompletionContext, items: Vec<LspCompletionItem>) {
        let selected_id = self.selected_item().map(|item| item.candidate_id);
        self.context = context;
        self.items = items;
        if let Some(selected_id) = selected_id
            && let Some(index) = self
                .items
                .iter()
                .position(|item| item.candidate_id == selected_id)
        {
            self.selected = index;
        } else if self.selected >= self.items.len() {
            self.selected = self.items.len().saturating_sub(1);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn context(&self) -> &LspCompletionContext {
        &self.context
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> LspCompletionKeyResult {
        if self.items.is_empty() {
            return LspCompletionKeyResult::Ignored;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('n') => {
                    self.select_next();
                    self.selection_changed_result()
                }
                KeyCode::Char('p') => {
                    self.select_prev();
                    self.selection_changed_result()
                }
                _ => LspCompletionKeyResult::Ignored,
            };
        }

        match key.code {
            KeyCode::Tab => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.select_prev();
                } else {
                    self.select_next();
                }
                self.selection_changed_result()
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.select_prev();
                self.selection_changed_result()
            }
            KeyCode::Down => {
                self.select_next();
                self.selection_changed_result()
            }
            KeyCode::Enter => self
                .selected_item()
                .cloned()
                .map(|item| {
                    if item.resolve_available && !item.resolved {
                        LspCompletionKeyResult::Resolve {
                            context: self.context.clone(),
                            item: Box::new(item),
                            accept_after_resolve: true,
                        }
                    } else {
                        LspCompletionKeyResult::Apply {
                            context: self.context.clone(),
                            item: Box::new(item),
                        }
                    }
                })
                .unwrap_or(LspCompletionKeyResult::Consumed),
            KeyCode::Esc => LspCompletionKeyResult::Close {
                context: self.context.clone(),
            },
            // Typing and deletion must continue through the normal editor path.
            KeyCode::Char(_) | KeyCode::Backspace => LspCompletionKeyResult::Ignored,
            _ => LspCompletionKeyResult::Ignored,
        }
    }

    pub fn render_overlay(
        &self,
        surface: &mut Surface,
        cursor_x: usize,
        cursor_y: usize,
        theme: &Theme,
    ) {
        if self.items.is_empty() || surface.width == 0 || surface.height == 0 {
            return;
        }

        let visible_count = self.items.len().min(MAX_VISIBLE_ITEMS).min(surface.height);
        if visible_count == 0 {
            return;
        }
        let start = if self.selected >= visible_count {
            self.selected + 1 - visible_count
        } else {
            0
        };
        let end = (start + visible_count).min(self.items.len());
        let list_width = self.items[start..end]
            .iter()
            .map(Self::item_display_width)
            .max()
            .unwrap_or(1)
            .max(1)
            .min(surface.width);
        let list_height = end - start;

        let x = cursor_x.min(surface.width.saturating_sub(list_width));
        let y = if cursor_y + list_height < surface.height {
            cursor_y + 1
        } else {
            cursor_y.saturating_sub(list_height)
        };

        let default_style = CellStyle {
            bg: Some(theme.markdown_link_hover_bg()),
            ..CellStyle::default()
        };
        let selected_style = CellStyle {
            bg: Some(theme.markdown_link_hover_selected_bg()),
            ..CellStyle::default()
        };

        for (row, item_idx) in (start..end).enumerate() {
            let style = if item_idx == self.selected {
                &selected_style
            } else {
                &default_style
            };
            let inner_y = y + row;
            surface.fill_region(x, inner_y, list_width, ' ', style);

            let display = Self::item_display_text(&self.items[item_idx]);
            let (display, _) = truncate_to_width(&display, list_width);
            surface.put_str(x, inner_y, display, style);
        }
    }

    fn item_display_text(item: &LspCompletionItem) -> String {
        match item.detail.as_deref().filter(|detail| !detail.is_empty()) {
            Some(detail) => format!("{}  {}", item.label, detail),
            None => item.label.clone(),
        }
    }

    fn item_display_width(item: &LspCompletionItem) -> usize {
        display_width(&Self::item_display_text(item))
    }

    fn select_next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }

    fn select_prev(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    fn selected_item(&self) -> Option<&LspCompletionItem> {
        self.items.get(self.selected)
    }

    pub fn selected_resolve_request(
        &self,
    ) -> Option<(LspCompletionContext, Box<LspCompletionItem>)> {
        self.selected_item()
            .filter(|item| item.resolve_available && !item.resolved)
            .cloned()
            .map(|item| (self.context.clone(), Box::new(item)))
    }

    fn selection_changed_result(&self) -> LspCompletionKeyResult {
        self.selected_resolve_request()
            .map(|(context, item)| LspCompletionKeyResult::Resolve {
                context,
                item,
                accept_after_resolve: false,
            })
            .unwrap_or(LspCompletionKeyResult::Consumed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::style::Color;

    fn item(label: &str, detail: Option<&str>) -> LspCompletionItem {
        LspCompletionItem {
            label: label.to_string(),
            detail: detail.map(str::to_string),
            ..LspCompletionItem::default()
        }
    }

    fn unresolved_item(candidate_id: u64, label: &str) -> LspCompletionItem {
        LspCompletionItem {
            candidate_id,
            label: label.to_string(),
            resolve_available: true,
            ..LspCompletionItem::default()
        }
    }

    fn context() -> LspCompletionContext {
        LspCompletionContext {
            uri: "file:///workspace/main.ts".to_string(),
            generation: 7,
            line: 2,
            character_utf16: 5,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn navigation_cycles_and_enter_applies_selected_item() {
        let mut popup =
            LspCompletionPopup::new(context(), vec![item("alpha", None), item("beta", None)]);

        assert_eq!(
            popup.handle_key(key(KeyCode::Down)),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.handle_key(key(KeyCode::Enter)),
            LspCompletionKeyResult::Apply {
                context: context(),
                item: Box::new(item("beta", None)),
            }
        );
        assert_eq!(
            popup.handle_key(ctrl('n')),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.selected_item().map(|item| item.label.as_str()),
            Some("alpha")
        );
        assert_eq!(
            popup.handle_key(ctrl('p')),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.selected_item().map(|item| item.label.as_str()),
            Some("beta")
        );
    }

    #[test]
    fn tab_backtab_and_arrow_keys_navigate() {
        let mut popup = LspCompletionPopup::new(context(), vec![item("a", None), item("b", None)]);

        assert_eq!(
            popup.handle_key(key(KeyCode::Tab)),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.selected_item().map(|item| item.label.as_str()),
            Some("b")
        );
        assert_eq!(
            popup.handle_key(key(KeyCode::BackTab)),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.selected_item().map(|item| item.label.as_str()),
            Some("a")
        );
        assert_eq!(
            popup.handle_key(key(KeyCode::Up)),
            LspCompletionKeyResult::Consumed
        );
        assert_eq!(
            popup.selected_item().map(|item| item.label.as_str()),
            Some("b")
        );
    }

    #[test]
    fn typing_and_backspace_fall_through() {
        let mut popup = LspCompletionPopup::new(context(), vec![item("alpha", None)]);

        assert_eq!(
            popup.handle_key(key(KeyCode::Char('x'))),
            LspCompletionKeyResult::Ignored
        );
        assert_eq!(
            popup.handle_key(key(KeyCode::Backspace)),
            LspCompletionKeyResult::Ignored
        );
    }

    #[test]
    fn unresolved_selection_resolves_and_enter_defers_acceptance() {
        let first = unresolved_item(41, "alpha");
        let second = unresolved_item(42, "beta");
        let mut popup = LspCompletionPopup::new(context(), vec![first, second.clone()]);

        assert_eq!(
            popup.handle_key(key(KeyCode::Down)),
            LspCompletionKeyResult::Resolve {
                context: context(),
                item: Box::new(second.clone()),
                accept_after_resolve: false,
            }
        );
        assert_eq!(
            popup.handle_key(key(KeyCode::Enter)),
            LspCompletionKeyResult::Resolve {
                context: context(),
                item: Box::new(second),
                accept_after_resolve: true,
            }
        );
    }

    #[test]
    fn resolved_update_keeps_selection_by_candidate_identity() {
        let mut popup = LspCompletionPopup::new(
            context(),
            vec![unresolved_item(1, "alpha"), unresolved_item(2, "beta")],
        );
        let _ = popup.handle_key(key(KeyCode::Down));
        let mut beta = unresolved_item(2, "beta");
        beta.detail = Some("resolved detail".to_string());
        beta.resolved = true;
        popup.set_items(context(), vec![unresolved_item(1, "alpha"), beta.clone()]);

        assert_eq!(popup.selected_item(), Some(&beta));
        assert!(matches!(
            popup.handle_key(key(KeyCode::Enter)),
            LspCompletionKeyResult::Apply { item, .. } if *item == beta
        ));
    }

    #[test]
    fn render_shows_label_detail_and_at_most_eight_rows() {
        let items = (0..10)
            .map(|index| item(&format!("item{index}"), Some("detail")))
            .collect();
        let popup = LspCompletionPopup::new(context(), items);
        let mut surface = Surface::new(30, 12);

        popup.render_overlay(&mut surface, 0, 0, &Theme::dark());

        let first_row: String = (0..20).map(|x| surface.get(x, 1).symbol.as_str()).collect();
        assert!(first_row.contains("item0  detail"));
        assert_eq!(surface.get(0, 1).style.bg, Some(Color::Grey));
        assert_eq!(surface.get(0, 8).style.bg, Some(Color::DarkGrey));
        assert_eq!(surface.get(0, 9).style.bg, None);
    }

    #[test]
    fn empty_popup_does_not_render() {
        let popup = LspCompletionPopup::new(context(), Vec::new());
        let mut surface = Surface::new(10, 4);
        popup.render_overlay(&mut surface, 0, 0, &Theme::dark());
        assert_eq!(surface.get(0, 1).style.bg, None);
    }
}
