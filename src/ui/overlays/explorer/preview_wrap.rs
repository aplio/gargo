//! Soft-wrap layout shared by the explorer sidebar and popup previews.
//!
//! Scroll positions stay in logical lines (so "jump to line N" targets keep
//! working); wrapping only changes how many screen rows each line occupies.

use crate::ui::text::{DisplayWindow, slice_display_window, wrap_display_windows};

/// One screen row of a preview: the logical line it belongs to and the slice
/// of that line shown on the row.
pub(super) struct PreviewRow<'a> {
    pub line_idx: usize,
    pub window: DisplayWindow<'a>,
}

/// Lay out up to `max_rows` screen rows starting at logical line `scroll`.
/// With `wrap` off, each line is one row windowed at `hscroll`; with it on,
/// long lines continue onto following rows and `hscroll` is ignored.
pub(super) fn preview_rows(
    lines: &[String],
    scroll: usize,
    width: usize,
    max_rows: usize,
    wrap: bool,
    hscroll: usize,
) -> Vec<PreviewRow<'_>> {
    let mut rows = Vec::with_capacity(max_rows);
    for (line_idx, line) in lines.iter().enumerate().skip(scroll) {
        if rows.len() >= max_rows {
            break;
        }
        if wrap {
            for window in wrap_display_windows(line, width) {
                if rows.len() >= max_rows {
                    break;
                }
                rows.push(PreviewRow { line_idx, window });
            }
        } else {
            rows.push(PreviewRow {
                line_idx,
                window: slice_display_window(line, hscroll, width),
            });
        }
    }
    rows
}

/// Largest logical-line scroll that still fills the pane: the first line from
/// which the remaining lines fit in `body_h` rows. A single line taller than
/// the pane can still be scrolled to (its tail is clipped).
pub(super) fn preview_max_scroll(
    lines: &[String],
    width: usize,
    body_h: usize,
    wrap: bool,
) -> usize {
    if body_h == 0 || lines.is_empty() {
        return 0;
    }
    if !wrap {
        return lines.len().saturating_sub(body_h);
    }
    max_scroll_by_heights(lines.len(), body_h, |idx| {
        wrap_display_windows(&lines[idx], width).len()
    })
}

/// Largest scroll (in logical items) such that items from there to the end
/// fill at most `body_h` rows, where item `idx` occupies `height(idx)` rows.
/// The last item is always reachable even when taller than the pane.
pub(super) fn max_scroll_by_heights(
    len: usize,
    body_h: usize,
    height: impl Fn(usize) -> usize,
) -> usize {
    if body_h == 0 || len == 0 {
        return 0;
    }
    let mut used = 0usize;
    for idx in (0..len).rev() {
        used += height(idx);
        if used > body_h {
            return (idx + 1).min(len - 1);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn wrap_splits_long_lines_across_rows() {
        let l = lines(&["abcdefgh", "xy"]);
        let rows = preview_rows(&l, 0, 3, 10, true, 0);
        let got: Vec<(usize, &str)> = rows
            .iter()
            .map(|r| (r.line_idx, r.window.visible))
            .collect();
        assert_eq!(got, vec![(0, "abc"), (0, "def"), (0, "gh"), (1, "xy")]);
    }

    #[test]
    fn no_wrap_truncates_and_honors_hscroll() {
        let l = lines(&["abcdefgh", "xy"]);
        let rows = preview_rows(&l, 0, 3, 10, false, 2);
        let got: Vec<&str> = rows.iter().map(|r| r.window.visible).collect();
        assert_eq!(got, vec!["cde", ""]);
    }

    #[test]
    fn rows_are_capped_at_max_rows() {
        let l = lines(&["abcdefgh", "xy"]);
        assert_eq!(preview_rows(&l, 0, 3, 2, true, 0).len(), 2);
    }

    #[test]
    fn max_scroll_accounts_for_wrapped_rows() {
        // Rows per line at width 3: 3, 1, 1, 2.
        let l = lines(&["abcdefgh", "a", "b", "abcd"]);
        assert_eq!(preview_max_scroll(&l, 3, 4, true), 1);
        assert_eq!(preview_max_scroll(&l, 3, 3, true), 2);
        assert_eq!(preview_max_scroll(&l, 3, 10, true), 0);
        assert_eq!(preview_max_scroll(&l, 3, 3, false), 1);
        // A last line taller than the pane is still reachable.
        assert_eq!(preview_max_scroll(&l, 1, 2, true), 3);
    }
}
