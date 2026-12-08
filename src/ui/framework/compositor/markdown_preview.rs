//! Live Markdown preview panes: an editor window that shows its buffer as
//! rendered Markdown instead of source. The preview shares the buffer (and
//! so its cursor) with the source pane, re-renders on every edit, and
//! scrolls with the source pane's viewport.

use super::*;
use crate::core::document::Document;
use crate::ui::markdown::{MarkdownCache, is_markdown_path, paint_md_line, row_for_source_pos};
use crate::ui::text::truncate_to_width;

/// How long a placeholder image may go unpainted before the terminal's copy
/// is freed. Long enough that scrolling past and back doesn't re-send it.
const VIRTUAL_IMAGE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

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
            .insert(preview, PreviewPane::default());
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
    /// body scrolled by [`preview_scroll`].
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

        let Some(pane) = self.markdown_previews.get_mut(&window_id) else {
            return;
        };
        let PreviewPane { cache, view } = pane;
        // The path matters too: saving an untitled buffer changes where
        // relative image links resolve.
        let content_key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (buffer.id, buffer.version, &buffer.file_path).hash(&mut h);
            h.finish()
        };
        let base_dir = buffer
            .file_path
            .as_deref()
            .and_then(std::path::Path::parent);
        let lines = cache.get_or_render_with(content_key, text_w, ctx.theme, base_dir, || {
            buffer.rope.to_string()
        });

        let scroll = preview_scroll(
            lines,
            buffer.rope.len_lines(),
            *view,
            buffer.scroll_offset,
            buffer.cursor_line(),
            body_h,
        );
        *view = Some(PreviewView {
            scroll,
            top_line: buffer.scroll_offset,
        });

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
    /// frame. Each (image, size) has its own id and is sent once; images
    /// not painted for [`VIRTUAL_IMAGE_TTL`] are freed in the terminal so a
    /// long session doesn't pile them up.
    pub(super) fn flush_virtual_images(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        let now = std::time::Instant::now();
        for image in std::mem::take(&mut self.pending_virtual_images) {
            if let Some(last_painted) = self.sent_virtual_images.get_mut(&image.id) {
                *last_painted = now;
                continue;
            }
            let Some(data) = crate::ui::image::virtual_image_data(image.key) else {
                continue;
            };
            crate::ui::image::transmit_virtual_image(
                stdout, image.id, image.cols, image.rows, &data,
            )?;
            self.sent_virtual_images.insert(image.id, now);
        }
        let expired: Vec<u32> = self
            .sent_virtual_images
            .iter()
            .filter(|(_, at)| now.duration_since(**at) >= VIRTUAL_IMAGE_TTL)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            crate::ui::image::delete_virtual_image(stdout, id)?;
            self.sent_virtual_images.remove(&id);
        }
        Ok(())
    }

    /// Free every placeholder image sent to the terminal (on exit).
    pub fn release_virtual_images(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        for id in std::mem::take(&mut self.sent_virtual_images).into_keys() {
            crate::ui::image::delete_virtual_image(stdout, id)?;
        }
        stdout.flush()
    }
}

/// Rows of context kept between the cursor's block and the preview's edges.
const PREVIEW_SCROLL_MARGIN: usize = 2;

/// A live preview window's state.
#[derive(Default)]
pub(crate) struct PreviewPane {
    cache: MarkdownCache,
    /// Where the last frame was scrolled, so the next one moves from there.
    view: Option<PreviewView>,
}

#[derive(Clone, Copy)]
pub(super) struct PreviewView {
    /// First rendered row shown.
    scroll: usize,
    /// The source pane's top line at the time.
    top_line: usize,
}

/// First rendered row to show. The preview moves with the source pane's
/// viewport: when the source's top line changes, by the matching number of
/// rendered rows; when it doesn't (the cursor moved inside the view), not
/// at all. On top of that it nudges as little as needed to keep the
/// cursor's spot [`PREVIEW_SCROLL_MARGIN`] rows inside the preview, since
/// rendered text can be taller than its source. Remembering the previous
/// scroll (`prev`) is what keeps those nudges from springing back when the
/// cursor turns around.
fn preview_scroll(
    lines: &[crate::ui::markdown::MdLine],
    total_lines: usize,
    prev: Option<PreviewView>,
    top_line: usize,
    cursor_line: usize,
    body_h: usize,
) -> usize {
    let max_scroll = lines.len().saturating_sub(body_h);
    let row = |line| row_for_source_pos(lines, line, total_lines);
    let base = match prev {
        Some(p) if p.top_line == top_line => p.scroll,
        Some(p) => (p.scroll + row(top_line)).saturating_sub(row(p.top_line)),
        None => row(top_line),
    };
    let cursor = row(cursor_line);
    let margin = PREVIEW_SCROLL_MARGIN.min(body_h.saturating_sub(1) / 2);
    let lowest = (cursor + margin + 1).saturating_sub(body_h);
    let highest = cursor.saturating_sub(margin);
    base.clamp(lowest, highest.max(lowest)).min(max_scroll)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::language::LanguageRegistry;
    use crate::syntax::theme::Theme;
    use crate::ui::markdown::render_markdown;

    /// Scroll positions while the cursor walks `path` with a source pane of
    /// `src_h` lines that scrolls like the editor (no scrolloff).
    fn walk(src: &str, src_h: usize, body_h: usize, path: &[usize]) -> Vec<usize> {
        let theme = Theme::dark();
        let lines = render_markdown(src, 40, &theme, &LanguageRegistry::new());
        let total = src.lines().count();
        let (mut top, mut view) = (0usize, None);
        let mut out = Vec::new();
        for &cursor in path {
            if cursor < top {
                top = cursor;
            } else if cursor >= top + src_h {
                top = cursor + 1 - src_h;
            }
            let scroll = preview_scroll(&lines, total, view, top, cursor, body_h);
            view = Some(PreviewView {
                scroll,
                top_line: top,
            });
            out.push(scroll);
        }
        out
    }

    fn doc() -> String {
        (0..30)
            .map(|k| format!("## H{k}\n\n## G{k}\n- a\n- b\n"))
            .collect()
    }

    #[test]
    fn scroll_only_moves_with_the_cursor_direction() {
        let src = doc();
        let down: Vec<usize> = (0..60).collect();
        let up: Vec<usize> = (0..60).rev().collect();
        let path: Vec<usize> = down.iter().chain(&up).copied().collect();
        let scrolls = walk(&src, 15, 15, &path);
        let (d, u) = scrolls.split_at(60);
        assert!(d.windows(2).all(|w| w[0] <= w[1]), "down: {d:?}");
        assert!(u.windows(2).all(|w| w[0] >= w[1]), "up: {u:?}");
        assert_eq!(*u.last().unwrap(), 0);
    }

    #[test]
    fn turning_around_does_not_spring_back() {
        let src = doc();
        // Walk down until the preview had to nudge, then step back up a
        // few lines inside the source view: the preview must hold still.
        let mut path: Vec<usize> = (0..14).collect();
        path.extend([13, 12, 11, 10]);
        let scrolls = walk(&src, 15, 15, &path);
        let at_turn = scrolls[13];
        assert!(at_turn > 0, "expected a nudge: {scrolls:?}");
        assert!(scrolls[14..].iter().all(|&s| s == at_turn), "{scrolls:?}");
    }
}
