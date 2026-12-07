//! Live Markdown preview panes: an editor window that shows its buffer as
//! rendered Markdown instead of source. The preview shares the buffer (and
//! so its cursor) with the source pane, re-renders on every edit, and keeps
//! the cursor's block level with the cursor row in the editor.

use super::*;
use crate::core::document::Document;
use crate::ui::markdown::{MarkdownCache, is_markdown_path, paint_md_line, row_for_source_line};
use crate::ui::text::truncate_to_width;

impl Compositor {
    /// Open a preview of `buffer_id` to the right of the focused window, or
    /// close every preview of it when one is already open. Focus stays on
    /// the source window. Returns whether a preview is now open.
    pub fn toggle_markdown_preview(
        &mut self,
        buffer_id: BufferId,
        cols: usize,
        rows: usize,
    ) -> Result<bool, String> {
        self.prune_markdown_previews();
        let area = self
            .editor_rect_for_dims(cols, rows)
            .ok_or_else(|| "No editor area available".to_string())?;
        let showing: Vec<WindowId> = self
            .window_manager
            .layout(area)
            .panes
            .iter()
            .filter(|p| {
                p.buffer_id == buffer_id && self.markdown_previews.contains_key(&p.window_id)
            })
            .map(|p| p.window_id)
            .collect();

        if !showing.is_empty() {
            let origin = self.window_manager.focused_window_id();
            for window_id in showing {
                self.markdown_previews.remove(&window_id);
                if self.window_manager.focus_window_id(window_id).is_ok() {
                    self.window_manager.close_focused()?;
                }
            }
            // The origin may have been one of the previews.
            let _ = self.window_manager.focus_window_id(origin);
            return Ok(false);
        }

        // Toggling from inside a preview of another buffer: nothing to open.
        if self
            .markdown_previews
            .contains_key(&self.window_manager.focused_window_id())
        {
            return Err("Focus a source window to open its preview".to_string());
        }
        let origin = self.window_manager.focused_window_id();
        self.split_focused_window(WindowSplitAxis::Vertical, buffer_id, cols, rows)?;
        let preview = self.window_manager.focused_window_id();
        self.markdown_previews
            .insert(preview, MarkdownCache::default());
        self.window_manager.focus_window_id(origin)?;
        Ok(true)
    }

    pub fn is_markdown_preview_window(&self, window_id: WindowId) -> bool {
        self.markdown_previews.contains_key(&window_id)
    }

    pub fn focused_window_is_markdown_preview(&self) -> bool {
        self.is_markdown_preview_window(self.window_manager.focused_window_id())
    }

    /// Forget previews whose windows were closed.
    pub(super) fn prune_markdown_previews(&mut self) {
        if self.markdown_previews.is_empty() {
            return;
        }
        let alive: std::collections::HashSet<WindowId> = self
            .window_manager
            .window_ids_by_creation()
            .into_iter()
            .collect();
        self.markdown_previews.retain(|id, _| alive.contains(id));
    }

    /// Whether `buffer` should render as Markdown in a preview window. A
    /// preview whose window was switched to a non-Markdown file falls back
    /// to the normal text view.
    pub(super) fn previews_as_markdown(buffer: &Document) -> bool {
        buffer.file_path.as_deref().is_none_or(is_markdown_path)
    }

    /// Paint `buffer` as rendered Markdown into `rect`: a title row, then the
    /// body scrolled so the cursor's block sits on the same screen row as
    /// the cursor in the source pane.
    pub(super) fn render_markdown_preview_pane(
        &mut self,
        ctx: &RenderContext,
        window_id: WindowId,
        buffer: &Document,
        rect: PaneRect,
    ) {
        let PaneRect {
            x,
            y,
            width,
            height,
        } = rect;
        if width == 0 || height == 0 {
            return;
        }
        let default_style = CellStyle::default();
        let title_style = CellStyle {
            dim: true,
            ..CellStyle::default()
        };
        let name = buffer
            .file_path
            .as_deref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| buffer.display_name());
        let title = format!("PREVIEW[md]: {name}");
        let (title, used) = truncate_to_width(&title, width);
        self.current.put_str(x, y, title, &title_style);
        self.current
            .fill_region(x + used, y, width - used, ' ', &title_style);

        let body_y = y + 1;
        let body_h = height - 1;
        if body_h == 0 {
            return;
        }
        // One column of padding on each side keeps text off the dividers.
        let text_x = x + 1;
        let text_w = width.saturating_sub(2).max(1);

        let Some(cache) = self.markdown_previews.get_mut(&window_id) else {
            return;
        };
        let content_key = (buffer.id as u64) << 40 ^ buffer.version;
        let base_dir = buffer
            .file_path
            .as_deref()
            .and_then(std::path::Path::parent);
        let lines = cache.get_or_render_with(content_key, text_w, ctx.theme, base_dir, || {
            buffer.rope.to_string()
        });

        // Keep the cursor's block at the cursor's row in the source pane.
        let cursor_line = buffer.cursor_line();
        let cursor_screen_row = cursor_line.saturating_sub(buffer.scroll_offset);
        let anchor = row_for_source_line(lines, cursor_line);
        let max_scroll = lines.len().saturating_sub(body_h);
        let scroll = anchor
            .saturating_sub(cursor_screen_row.min(body_h.saturating_sub(1)))
            .min(max_scroll);

        for row in 0..body_h {
            let screen_row = body_y + row;
            self.current
                .fill_region(x, screen_row, width, ' ', &default_style);
            let Some(line) = lines.get(scroll + row) else {
                continue;
            };
            paint_md_line(&mut self.current, text_x, screen_row, text_w, line);
            if let Some(image) = line.image
                && !self.pending_virtual_images.contains(&image)
            {
                self.pending_virtual_images.push(image);
            }
        }
    }

    /// Make sure the terminal holds every placeholder image painted this
    /// frame, at the size it was laid out with. Images are sent once and
    /// only re-placed when their cell size changes.
    pub(super) fn flush_virtual_images(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        for image in std::mem::take(&mut self.pending_virtual_images) {
            match self.sent_virtual_images.get(&image.id) {
                Some(&(cols, rows)) if (cols, rows) == (image.cols, image.rows) => {}
                Some(_) => {
                    crate::ui::image::place_virtual_image(
                        stdout, image.id, image.cols, image.rows,
                    )?;
                    self.sent_virtual_images
                        .insert(image.id, (image.cols, image.rows));
                }
                None => {
                    let Some(data) = crate::ui::image::virtual_image_by_id(image.id) else {
                        continue;
                    };
                    crate::ui::image::transmit_virtual_image(
                        stdout, image.id, image.cols, image.rows, &data,
                    )?;
                    self.sent_virtual_images
                        .insert(image.id, (image.cols, image.rows));
                }
            }
        }
        Ok(())
    }
}
