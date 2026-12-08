//! Render Markdown into styled terminal rows (ANSI cell attributes only).
//!
//! The output is pure data, so callers (the explorer preview today) only paint
//! the rows. Layout is width-dependent (word wrap, table column sizing), so the
//! result is valid for the `width` it was computed for.

use comrak::nodes::{AstNode, ListType, NodeValue, TableAlignment};
use std::path::Path;

use comrak::{Arena, Options, parse_document};
use crossterm::style::Color;

use crate::syntax::highlight::{HighlightSpan, highlight_text};
use crate::syntax::language::LanguageRegistry;
use crate::syntax::theme::Theme;
use crate::ui::framework::cell::CellStyle;
use crate::ui::text::{char_display_width, display_width, truncate_to_width};

/// A run of text sharing one style. Never contains a newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdSpan {
    pub text: String,
    pub style: CellStyle,
    /// Kitty Unicode-placeholder cells: each grapheme (U+10EEEE plus row and
    /// column marks) fills exactly one cell and must be written whole.
    pub placeholder: bool,
}

/// Size and id of an image a caller can show through kitty placeholders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    /// Content key of the decoded image ([`crate::ui::image::ImageKey`]).
    pub key: u64,
    pub width: u32,
    pub height: u32,
}

/// The placeholder grid an image row belongs to: the terminal needs the
/// image transmitted with this id and size before the cells resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdImageRef {
    /// Content key of the decoded image to transmit.
    pub key: u64,
    /// Terminal image id, unique per (key, size).
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
}

/// Resolves an image URL from the document to a displayable image, or
/// `None` to fall back to the `[image: alt]` text.
pub type ImageLookup<'a> = &'a dyn Fn(&str) -> Option<ImageInfo>;

/// Tallest an image may be laid out, in rows, so one picture doesn't push
/// the rest of a preview off screen.
const MAX_IMAGE_ROWS: usize = 20;

/// One screen row of rendered Markdown. `fill` styles the columns after the
/// last span (code blocks paint their background to the full width).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MdLine {
    pub spans: Vec<MdSpan>,
    pub fill: CellStyle,
    /// 0-based source line this row came from (the start of its block, or
    /// the exact line inside code blocks and tables). Used to keep a
    /// preview scrolled in step with the editor cursor.
    pub src_line: usize,
    /// Set on rows made of placeholder cells.
    pub image: Option<MdImageRef>,
}

impl MdLine {
    /// The row's text without styles (handy for tests and search).
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

pub fn is_markdown_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdx"))
}

fn comrak_options() -> Options {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    // `[-]`, `[/]`, … are task states too (in progress, cancelled).
    options.parse.relaxed_tasklist_matching = true;
    options.extension.front_matter_delimiter = Some("---".to_string());
    options
}

/// Lay out `src` as rows at most `width` display columns wide.
pub fn render_markdown(
    src: &str,
    width: usize,
    theme: &Theme,
    langs: &LanguageRegistry,
) -> Vec<MdLine> {
    render_markdown_with_images(src, width, theme, langs, None, None)
}

/// Like [`render_markdown`], laying out paragraphs that hold a single image
/// as kitty placeholder rows when `images` resolves the image. Relative link
/// targets resolve against `link_base` (the document's directory) into
/// `file://` hyperlinks.
pub fn render_markdown_with_images(
    src: &str,
    width: usize,
    theme: &Theme,
    langs: &LanguageRegistry,
    images: Option<ImageLookup>,
    link_base: Option<&Path>,
) -> Vec<MdLine> {
    let width = width.max(1);
    let arena = Arena::new();
    let root = parse_document(&arena, src, &comrak_options());
    let mut r = Renderer {
        out: Vec::new(),
        width,
        styles: Styles::new(theme),
        theme,
        langs,
        src_line: 0,
        images,
        link_base,
    };
    r.blocks(root, &[], &[], false, 0);
    // Drop trailing blank rows left by block spacing.
    while r.out.last().is_some_and(|l| l.text().trim().is_empty()) {
        r.out.pop();
    }
    r.out
}

struct Styles {
    base: CellStyle,
    dim: CellStyle,
    /// Indexed by heading level - 1.
    headings: [HeadingStyle; 6],
    rule: CellStyle,
    code_bg: Color,
    /// Text color of inline code and of code blocks without a highlighted
    /// language, so code reads as code even where nothing colors it.
    code_fg: Option<Color>,
    link: CellStyle,
    marker: CellStyle,
    quote_bar: CellStyle,
    task_style: TaskStyle,
    task_open: CellStyle,
    task_done: CellStyle,
    task_other: CellStyle,
}

/// How task-list checkboxes are drawn (`[theme.markdown] task_style`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskStyle {
    /// `[ ]` / `[x]` / `[-]`: the source text, colored by state.
    Brackets,
    /// ☐ / ☑ / ☒
    Box,
    /// ○ / ✓ / ◐
    Check,
    /// ⬜ / ✅ / 🔶 (two columns wide)
    Emoji,
}

impl TaskStyle {
    fn parse(name: Option<&str>) -> Self {
        match name.map(str::to_ascii_lowercase).as_deref() {
            Some("box") => Self::Box,
            Some("check") => Self::Check,
            Some("emoji") => Self::Emoji,
            _ => Self::Brackets,
        }
    }
}

impl Styles {
    fn new(theme: &Theme) -> Self {
        let ui = &theme.ui;
        Self {
            base: CellStyle::default(),
            dim: CellStyle {
                fg: Some(ui.dim),
                ..CellStyle::default()
            },
            headings: std::array::from_fn(|i| HeadingStyle::resolve(theme, i as u8 + 1)),
            rule: CellStyle {
                fg: Some(ui.faint),
                ..CellStyle::default()
            },
            code_bg: ui.current_line_bg(),
            code_fg: match theme.markdown.code_fg.as_deref().map(str::trim) {
                Some("none") | Some("") => None,
                Some(c) => crate::syntax::theme::parse_color(c),
                // Green like GitHub's code text: the theme's string color,
                // which is green in every preset.
                None => theme
                    .style_for_capture("string")
                    .and_then(|s| s.fg)
                    .or(Some(ui.git_added)),
            },
            link: CellStyle {
                fg: Some(ui.info),
                underlined: true,
                ..CellStyle::default()
            },
            marker: CellStyle {
                fg: Some(ui.accent),
                ..CellStyle::default()
            },
            quote_bar: CellStyle {
                fg: Some(ui.faint),
                ..CellStyle::default()
            },
            task_style: TaskStyle::parse(theme.markdown.task_style.as_deref()),
            task_open: CellStyle {
                fg: Some(ui.dim),
                ..CellStyle::default()
            },
            task_done: CellStyle {
                fg: Some(ui.git_added),
                ..CellStyle::default()
            },
            task_other: CellStyle {
                fg: Some(ui.warning),
                ..CellStyle::default()
            },
        }
    }
}

/// Fully resolved look of one heading level: the built-in default for the
/// level with `[theme.markdown.hN]` layered on top.
#[derive(Debug, Clone)]
struct HeadingStyle {
    text: CellStyle,
    marker: String,
    marker_style: CellStyle,
    rule: Option<char>,
    rule_style: CellStyle,
    rule_full_width: bool,
    margin_top: usize,
    margin_bottom: usize,
}

impl HeadingStyle {
    fn resolve(theme: &Theme, level: u8) -> Self {
        use crate::syntax::theme::parse_color;
        let ui = &theme.ui;
        let fg = match level {
            1 | 2 => ui.accent,
            3 => ui.info,
            4 => ui.warning,
            5 => ui.text,
            _ => ui.dim,
        };
        let mut text = CellStyle {
            fg: Some(fg),
            bold: true,
            italic: level >= 6,
            ..CellStyle::default()
        };
        let cfg = theme.markdown.heading(level);
        if let Some(c) = cfg.fg.as_deref().and_then(parse_color) {
            text.fg = Some(c);
        }
        // h1/h2 sit on a faint band of their own color by default; terminals
        // can't size text, so the band carries the hierarchy instead.
        text.bg = match cfg.bg.as_deref().map(str::trim) {
            Some("none") | Some("") => None,
            Some(c) => parse_color(c),
            None => match level {
                1 => text.fg.and_then(|c| ui.tint(c, 0.10)),
                2 => text.fg.and_then(|c| ui.tint(c, 0.06)),
                _ => None,
            },
        };
        if let Some(b) = cfg.bold {
            text.bold = b;
        }
        if let Some(b) = cfg.italic {
            text.italic = b;
        }
        if let Some(b) = cfg.underline {
            text.underlined = b;
        }
        let marker = cfg
            .marker
            .clone()
            .unwrap_or_else(|| format!("{} ", "#".repeat(level as usize)));
        let marker_style = CellStyle {
            fg: Some(ui.faint),
            bold: false,
            italic: false,
            underlined: false,
            ..text
        };
        let rule = match cfg.rule.as_deref() {
            None => match level {
                1 => Some('━'),
                2 => Some('─'),
                _ => None,
            },
            Some("none") | Some("") => None,
            Some("heavy") => Some('━'),
            Some("light") => Some('─'),
            Some("double") => Some('═'),
            Some("dashed") => Some('╌'),
            Some(other) => other.chars().next().filter(|c| char_display_width(*c) == 1),
        };
        let rule_fg = cfg
            .rule_fg
            .as_deref()
            .and_then(parse_color)
            .unwrap_or(if level == 1 { fg } else { ui.faint });
        Self {
            text,
            marker,
            marker_style,
            rule,
            rule_style: CellStyle {
                fg: Some(rule_fg),
                ..CellStyle::default()
            },
            rule_full_width: cfg.rule_full_width.unwrap_or(false),
            margin_top: cfg.margin_top.unwrap_or(0).min(8),
            margin_bottom: cfg.margin_bottom.unwrap_or(0).min(8),
        }
    }
}

/// Turn a Markdown link destination into a URL for an OSC 8 hyperlink.
/// Web, mail and file URLs pass through; relative paths resolve against
/// `base` into `file://` URLs. In-page anchors and other schemes get none.
fn hyperlink_target(url: &str, base: Option<&Path>) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('#') {
        return None;
    }
    let scheme_end = url.find(':').filter(|&i| {
        i > 1
            && url[..i]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    if let Some(i) = scheme_end {
        let scheme = url[..i].to_ascii_lowercase();
        return matches!(
            scheme.as_str(),
            "http" | "https" | "mailto" | "file" | "ftp"
        )
        .then(|| percent_encode_url(url));
    }
    // A local path: drop the fragment/query and resolve it.
    let path_part = url.split(['#', '?']).next().unwrap_or(url);
    let decoded = path_part.replace("%20", " ");
    let rel = Path::new(&decoded);
    let path = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        base?.join(rel)
    };
    let path = path.to_str()?;
    Some(format!("file://{}", percent_encode_url(path)))
}

/// Percent-encode bytes that may not appear raw in an OSC 8 URI (spaces,
/// non-ASCII). Existing `%XX` escapes are left alone.
fn percent_encode_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for b in url.bytes() {
        if (0x21..=0x7e).contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct Renderer<'t> {
    out: Vec<MdLine>,
    width: usize,
    styles: Styles,
    theme: &'t Theme,
    langs: &'t LanguageRegistry,
    /// Source line stamped onto rows as they are pushed.
    src_line: usize,
    images: Option<ImageLookup<'t>>,
    link_base: Option<&'t Path>,
}

fn span(text: impl Into<String>, style: CellStyle) -> MdSpan {
    MdSpan {
        text: text.into(),
        style,
        placeholder: false,
    }
}

/// URL of the image when `node` (a paragraph) holds one image and nothing
/// but whitespace around it.
fn sole_image_url<'a>(node: &'a AstNode<'a>) -> Option<String> {
    let mut url = None;
    for child in node.children() {
        match &child.data.borrow().value {
            NodeValue::Image(link) if url.is_none() => url = Some(link.url.clone()),
            NodeValue::SoftBreak | NodeValue::LineBreak => {}
            NodeValue::Text(t) if t.trim().is_empty() => {}
            _ => return None,
        }
    }
    url
}

fn spans_width(spans: &[MdSpan]) -> usize {
    spans.iter().map(|s| display_width(&s.text)).sum()
}

impl<'t> Renderer<'t> {
    fn push_line(&mut self, prefix: &[MdSpan], mut spans: Vec<MdSpan>, fill: CellStyle) {
        let mut line = prefix.to_vec();
        line.append(&mut spans);
        self.out.push(MdLine {
            spans: line,
            fill,
            src_line: self.src_line,
            image: None,
        });
    }

    fn blank(&mut self, prefix: &[MdSpan]) {
        // Keep quote bars continuous across paragraph gaps, but don't leave
        // list indentation as trailing whitespace.
        let kept: Vec<MdSpan> = prefix
            .iter()
            .filter(|s| !s.text.trim().is_empty())
            .cloned()
            .collect();
        self.push_line(&kept, Vec::new(), CellStyle::default());
    }

    /// Render the block children of `node`. The first emitted row uses
    /// `first`, every later row `rest` (list markers, quote bars).
    fn blocks<'a>(
        &mut self,
        node: &'a AstNode<'a>,
        first: &[MdSpan],
        rest: &[MdSpan],
        tight: bool,
        list_depth: usize,
    ) {
        let mut emitted_any = false;
        // A heading sets its own spacing below (`margin_bottom`), so the
        // usual blank row between blocks is skipped after one, unless the
        // next block is another heading.
        let mut after_heading = false;
        for child in node.children() {
            let start = self.out.len();
            let pfx = if emitted_any { rest } else { first };
            let is_heading = matches!(child.data.borrow().value, NodeValue::Heading(_));
            if emitted_any && !tight && (!after_heading || is_heading) {
                self.blank(rest);
            }
            let before_blank = self.out.len();
            self.block(child, pfx, rest, tight, list_depth);
            if self.out.len() == before_blank {
                // Nothing rendered (e.g. empty HTML): undo the separator.
                self.out.truncate(start);
            } else {
                emitted_any = true;
                after_heading = is_heading;
            }
        }
    }

    fn block<'a>(
        &mut self,
        node: &'a AstNode<'a>,
        first: &[MdSpan],
        rest: &[MdSpan],
        tight: bool,
        list_depth: usize,
    ) {
        let (value, start_line) = {
            let ast = node.data.borrow();
            (ast.value.clone(), ast.sourcepos.start.line)
        };
        self.src_line = start_line.saturating_sub(1);
        match value {
            NodeValue::Paragraph => {
                if let Some(url) = sole_image_url(node)
                    && self.image_block(&url, first, rest)
                {
                    return;
                }
                let runs = self.inlines(node, self.styles.base);
                self.wrap_runs(&runs, first, rest);
            }
            NodeValue::Heading(h) => {
                let hs = self.styles.headings[(h.level.clamp(1, 6) - 1) as usize].clone();
                if !self.out.is_empty() {
                    for _ in 0..hs.margin_top {
                        self.blank(rest);
                    }
                }
                let mut runs = Vec::new();
                if !hs.marker.is_empty() {
                    runs.push(span(hs.marker.clone(), hs.marker_style));
                }
                runs.extend(self.inlines(node, hs.text));
                let start = self.out.len();
                self.wrap_runs(&runs, first, rest);
                if hs.text.bg.is_some() {
                    let fill = CellStyle {
                        bg: hs.text.bg,
                        ..CellStyle::default()
                    };
                    for line in &mut self.out[start..] {
                        line.fill = fill;
                    }
                }
                if let Some(ch) = hs.rule
                    && self.out.len() > start
                {
                    let avail = self.width.saturating_sub(spans_width(rest)).max(1);
                    let w = if hs.rule_full_width {
                        avail
                    } else {
                        self.out
                            .iter()
                            .skip(start)
                            .map(|l| spans_width(&l.spans).saturating_sub(spans_width(rest)))
                            .max()
                            .unwrap_or(0)
                            .max(1)
                    };
                    let rule = ch.to_string().repeat(w.min(avail));
                    self.push_line(rest, vec![span(rule, hs.rule_style)], CellStyle::default());
                }
                for _ in 0..hs.margin_bottom {
                    self.blank(rest);
                }
            }
            NodeValue::CodeBlock(cb) => {
                // Fenced content starts on the line after the opening fence.
                if cb.fenced {
                    self.src_line += 1;
                }
                self.code_block(&cb.info, &cb.literal, first, rest);
            }
            NodeValue::HtmlBlock(h) => {
                let mut pfx = first;
                for line in h.literal.trim_end_matches('\n').lines() {
                    let runs = vec![span(line, self.styles.dim)];
                    self.wrap_runs(&runs, pfx, rest);
                    pfx = rest;
                }
            }
            NodeValue::FrontMatter(fm) => {
                let mut pfx = first;
                for line in fm.trim_end().lines() {
                    let runs = vec![span(line, self.styles.dim)];
                    self.wrap_runs(&runs, pfx, rest);
                    pfx = rest;
                }
            }
            NodeValue::ThematicBreak => {
                let avail = self.width.saturating_sub(spans_width(rest)).max(1);
                self.push_line(
                    first,
                    vec![span("─".repeat(avail), self.styles.rule)],
                    CellStyle::default(),
                );
            }
            NodeValue::BlockQuote | NodeValue::MultilineBlockQuote(_) => {
                let bar = span("▎ ", self.styles.quote_bar);
                let mut f = first.to_vec();
                f.push(bar.clone());
                let mut r = rest.to_vec();
                r.push(bar);
                self.blocks(node, &f, &r, false, list_depth);
            }
            NodeValue::List(list) => {
                self.list(
                    node,
                    list.list_type,
                    list.start,
                    list.tight,
                    first,
                    rest,
                    list_depth,
                );
            }
            NodeValue::Item(_) | NodeValue::TaskItem(_) => {
                // Items are handled by `list`; reaching here means a stray
                // item, so render its content in place.
                self.blocks(node, first, rest, tight, list_depth);
            }
            NodeValue::Table(t) => {
                self.table(node, &t.alignments, first, rest);
            }
            NodeValue::FootnoteDefinition(_)
            | NodeValue::DescriptionList
            | NodeValue::DescriptionItem(_)
            | NodeValue::DescriptionTerm
            | NodeValue::DescriptionDetails => {
                self.blocks(node, first, rest, tight, list_depth);
            }
            _ => {
                // Unknown block: render whatever inline text it carries.
                let runs = self.inlines(node, self.styles.base);
                if !runs.is_empty() {
                    self.wrap_runs(&runs, first, rest);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn list<'a>(
        &mut self,
        node: &'a AstNode<'a>,
        kind: ListType,
        start: usize,
        tight: bool,
        first: &[MdSpan],
        rest: &[MdSpan],
        depth: usize,
    ) {
        let bullets = ["•", "◦", "▪"];
        let items: Vec<_> = node.children().collect();
        let last_num = start + items.len().saturating_sub(1);
        let num_w = last_num.to_string().len();
        for (i, item) in items.iter().enumerate() {
            if i > 0 && !tight {
                self.blank(rest);
            }
            let task = match &item.data.borrow().value {
                NodeValue::TaskItem(c) => Some(*c),
                _ => None,
            };
            let (marker_text, marker_style) = match (kind, task) {
                (_, Some(state)) => self.task_marker(state),
                (ListType::Bullet, None) => (
                    format!("{} ", bullets[depth % bullets.len()]),
                    self.styles.marker,
                ),
                (ListType::Ordered, None) => (
                    format!("{:>w$}. ", start + i, w = num_w),
                    self.styles.marker,
                ),
            };
            let indent = " ".repeat(display_width(&marker_text));
            let mut f = if i == 0 {
                first.to_vec()
            } else {
                rest.to_vec()
            };
            f.push(span(marker_text, marker_style));
            let mut r = rest.to_vec();
            r.push(span(indent, self.styles.base));
            let before = self.out.len();
            self.blocks(item, &f, &r, tight, depth + 1);
            if self.out.len() == before {
                // Empty item: still show its marker.
                self.push_line(&f, Vec::new(), CellStyle::default());
            }
        }
    }

    /// Marker for a task item in state `state` (`None` = open, `Some('x')`
    /// = done, any other char = a custom state such as `-`).
    fn task_marker(&self, state: Option<char>) -> (String, CellStyle) {
        let (open, done, other) = (
            self.styles.task_open,
            self.styles.task_done,
            self.styles.task_other,
        );
        let done_state = matches!(state, Some('x' | 'X'));
        let text = match self.styles.task_style {
            TaskStyle::Brackets => match state {
                None => "[ ] ".to_string(),
                Some(c) => format!("[{}] ", if done_state { 'x' } else { c }),
            },
            TaskStyle::Box => match state {
                None => "☐ ".into(),
                Some(_) if done_state => "☑ ".into(),
                Some(_) => "☒ ".into(),
            },
            TaskStyle::Check => match state {
                None => "○ ".into(),
                Some(_) if done_state => "✓ ".into(),
                Some(_) => "◐ ".into(),
            },
            TaskStyle::Emoji => match state {
                None => "⬜ ".into(),
                Some(_) if done_state => "✅ ".into(),
                Some(_) => "🔶 ".into(),
            },
        };
        let style = match state {
            None => open,
            Some(_) if done_state => done,
            Some(_) => other,
        };
        (text, style)
    }

    /// Lay out a standalone image as placeholder rows. Returns false when
    /// the image can't be shown (no lookup, unresolved, not loaded yet).
    fn image_block(&mut self, url: &str, first: &[MdSpan], rest: &[MdSpan]) -> bool {
        let Some(info) = self.images.and_then(|lookup| lookup(url)) else {
            return false;
        };
        let avail = self
            .width
            .saturating_sub(spans_width(rest))
            .min(crate::ui::image::PLACEHOLDER_MAX_CELLS);
        if avail == 0 {
            return false;
        }
        let (cols, rows) = crate::ui::image::fit_cells(
            info.width,
            info.height,
            avail as u16,
            MAX_IMAGE_ROWS as u16,
        );
        let id = crate::ui::image::sized_image_id(info.key, cols, rows);
        let image = MdImageRef {
            key: info.key,
            id,
            cols,
            rows,
        };
        let style = CellStyle {
            fg: Some(crate::ui::image::placeholder_color(id)),
            ..CellStyle::default()
        };
        let mut pfx = first;
        for row in 0..rows as usize {
            let text: String = (0..cols as usize)
                .filter_map(|col| crate::ui::image::placeholder_cell(row, col))
                .collect();
            let cells = MdSpan {
                text,
                style,
                placeholder: true,
            };
            self.push_line(pfx, vec![cells], CellStyle::default());
            if let Some(last) = self.out.last_mut() {
                last.image = Some(image);
            }
            pfx = rest;
        }
        true
    }

    fn code_block(&mut self, info: &str, literal: &str, first: &[MdSpan], rest: &[MdSpan]) {
        let bg = CellStyle {
            bg: Some(self.styles.code_bg),
            ..CellStyle::default()
        };
        let lang = info.split_whitespace().next().unwrap_or("");
        // Expand tabs before highlighting: span offsets are bytes into the
        // text they were computed on, so expanding afterwards would shift
        // every span after a tab.
        let literal = literal.replace('\t', "    ");
        let def = self.langs.detect_by_name(lang);
        let spans = def
            .map(|def| highlight_text(&literal, def))
            .unwrap_or_default();
        // Unhighlighted blocks get the code color; highlighted ones leave
        // uncaptured text in the default color, like an editor would.
        let bg = CellStyle {
            fg: if def.is_none() {
                self.styles.code_fg
            } else {
                None
            },
            ..bg
        };
        let text = literal.strip_suffix('\n').unwrap_or(&literal);
        let avail = self
            .width
            .saturating_sub(spans_width(rest))
            .saturating_sub(1)
            .max(1);
        let mut pfx = first;
        let first_src = self.src_line;
        for (idx, line) in text.split('\n').enumerate() {
            self.src_line = first_src + idx;
            let runs = self.highlighted_runs(line, spans.get(&idx), bg);
            for chunk in hard_wrap(&runs, avail) {
                let mut row = vec![span(" ", bg)];
                row.extend(chunk);
                self.push_line(pfx, row, bg);
                pfx = rest;
            }
        }
    }

    fn highlighted_runs(
        &self,
        line: &str,
        spans: Option<&Vec<HighlightSpan>>,
        bg: CellStyle,
    ) -> Vec<MdSpan> {
        let Some(spans) = spans else {
            return vec![span(line, bg)];
        };
        // Per-byte capture; innermost (latest-starting) span wins.
        let mut out: Vec<MdSpan> = Vec::new();
        let mut styles: Vec<Option<&str>> = vec![None; line.len()];
        for s in spans {
            let end = s.end.min(line.len());
            for slot in styles.iter_mut().take(end).skip(s.start) {
                *slot = Some(s.capture_name.as_str());
            }
        }
        let mut i = 0;
        while i < line.len() {
            let cap = styles[i];
            let mut j = i + 1;
            while j < line.len() && (styles[j] == cap || !line.is_char_boundary(j)) {
                j += 1;
            }
            let style = cap
                .and_then(|c| self.theme.style_for_capture(c))
                .map(|ts| CellStyle {
                    fg: ts.fg,
                    bold: ts.bold,
                    italic: ts.italic,
                    ..bg
                })
                .unwrap_or(bg);
            out.push(span(&line[i..j], style));
            i = j;
        }
        out
    }

    fn table<'a>(
        &mut self,
        node: &'a AstNode<'a>,
        aligns: &[TableAlignment],
        first: &[MdSpan],
        rest: &[MdSpan],
    ) {
        let mut rows: Vec<(bool, Vec<Vec<MdSpan>>)> = Vec::new();
        let mut row_lines: Vec<usize> = Vec::new();
        let table_line = self.src_line;
        for row in node.children() {
            let header = matches!(row.data.borrow().value, NodeValue::TableRow(true));
            row_lines.push(row.data.borrow().sourcepos.start.line.saturating_sub(1));
            let base = if header {
                CellStyle {
                    bold: true,
                    ..self.styles.base
                }
            } else {
                self.styles.base
            };
            let cells = row
                .children()
                .map(|cell| {
                    let mut runs = self.inlines(cell, base);
                    for r in &mut runs {
                        r.text = r.text.replace('\n', " ");
                    }
                    runs
                })
                .collect();
            rows.push((header, cells));
        }
        let ncols = rows.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let mut widths = vec![1usize; ncols];
        for (_, cells) in &rows {
            for (i, c) in cells.iter().enumerate() {
                widths[i] = widths[i].max(spans_width(c));
            }
        }
        // Borders: "│ " before each column, " │" after the last, " │ " between.
        let avail = self.width.saturating_sub(spans_width(rest));
        let chrome = 3 * ncols + 1;
        if avail < chrome + ncols {
            // Not even one column per cell fits inside the borders: list each
            // row's cells as wrapped text instead of a clipped box.
            self.table_as_text(&rows, &row_lines, first, rest);
            return;
        }
        let budget = avail.saturating_sub(chrome).max(ncols);
        shrink_widths(&mut widths, budget);

        let border = self.styles.rule;
        let rule_line = |l: &str, m: &str, r: &str, widths: &[usize]| -> Vec<MdSpan> {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 == widths.len() { r } else { m });
            }
            vec![span(s, border)]
        };
        let mut pfx = first;
        self.push_line(pfx, rule_line("┌", "┬", "┐", &widths), CellStyle::default());
        pfx = rest;
        for (ri, (header, cells)) in rows.iter().enumerate() {
            self.src_line = row_lines.get(ri).copied().unwrap_or(table_line);
            let mut line = vec![span("│", border)];
            for (i, w) in widths.iter().enumerate() {
                line.push(span(" ", self.styles.base));
                let cell = cells.get(i).cloned().unwrap_or_default();
                let clipped = clip_runs(&cell, *w);
                let used = spans_width(&clipped);
                let pad = w.saturating_sub(used);
                let (lpad, rpad) = match aligns.get(i) {
                    Some(TableAlignment::Right) => (pad, 0),
                    Some(TableAlignment::Center) => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                if lpad > 0 {
                    line.push(span(" ".repeat(lpad), self.styles.base));
                }
                line.extend(clipped);
                if rpad > 0 {
                    line.push(span(" ".repeat(rpad), self.styles.base));
                }
                line.push(span(" │", border));
            }
            self.push_line(pfx, line, CellStyle::default());
            if *header && ri + 1 < rows.len() {
                self.push_line(pfx, rule_line("├", "┼", "┤", &widths), CellStyle::default());
            }
        }
        self.push_line(pfx, rule_line("└", "┴", "┘", &widths), CellStyle::default());
    }

    /// Narrow-pane table: one wrapped line per row, cells joined by ` │ `.
    fn table_as_text(
        &mut self,
        rows: &[(bool, Vec<Vec<MdSpan>>)],
        row_lines: &[usize],
        first: &[MdSpan],
        rest: &[MdSpan],
    ) {
        let table_line = self.src_line;
        let mut pfx = first;
        for (ri, (_, cells)) in rows.iter().enumerate() {
            self.src_line = row_lines.get(ri).copied().unwrap_or(table_line);
            let mut runs = Vec::new();
            for (ci, cell) in cells.iter().enumerate() {
                if ci > 0 {
                    runs.push(span(" │ ", self.styles.rule));
                }
                runs.extend(cell.iter().cloned());
            }
            self.wrap_runs(&runs, pfx, rest);
            pfx = rest;
        }
    }

    /// Flatten the inline children of `node` into styled runs. Hard line
    /// breaks are kept as `"\n"` runs for `wrap_runs`.
    fn inlines<'a>(&self, node: &'a AstNode<'a>, style: CellStyle) -> Vec<MdSpan> {
        let mut out = Vec::new();
        for child in node.children() {
            self.inline(child, style, &mut out);
        }
        out
    }

    fn inline<'a>(&self, node: &'a AstNode<'a>, style: CellStyle, out: &mut Vec<MdSpan>) {
        let value = node.data.borrow().value.clone();
        match value {
            NodeValue::Text(t) => out.push(span(t, style)),
            NodeValue::SoftBreak => out.push(span(" ", style)),
            NodeValue::LineBreak => out.push(span("\n", style)),
            NodeValue::Code(c) => out.push(span(
                c.literal,
                CellStyle {
                    bg: Some(self.styles.code_bg),
                    fg: self.styles.code_fg.or(style.fg),
                    ..style
                },
            )),
            NodeValue::HtmlInline(h) => out.push(span(h, self.styles.dim)),
            NodeValue::Emph => {
                for c in node.children() {
                    self.inline(
                        c,
                        CellStyle {
                            italic: true,
                            ..style
                        },
                        out,
                    );
                }
            }
            NodeValue::Strong => {
                for c in node.children() {
                    self.inline(
                        c,
                        CellStyle {
                            bold: true,
                            ..style
                        },
                        out,
                    );
                }
            }
            NodeValue::Strikethrough => {
                for c in node.children() {
                    self.inline(
                        c,
                        CellStyle {
                            crossed_out: true,
                            ..style
                        },
                        out,
                    );
                }
            }
            NodeValue::Underline => {
                for c in node.children() {
                    self.inline(
                        c,
                        CellStyle {
                            underlined: true,
                            ..style
                        },
                        out,
                    );
                }
            }
            NodeValue::Link(_) | NodeValue::WikiLink(_) => {
                let target = match &value {
                    NodeValue::Link(l) => hyperlink_target(&l.url, self.link_base),
                    _ => None,
                };
                let link = CellStyle {
                    fg: self.styles.link.fg,
                    underlined: true,
                    link: target
                        .as_deref()
                        .and_then(crate::ui::framework::style::LinkId::intern),
                    ..style
                };
                for c in node.children() {
                    self.inline(c, link, out);
                }
            }
            NodeValue::Image(_) => {
                let img = CellStyle {
                    fg: self.styles.link.fg,
                    ..style
                };
                out.push(span("[image: ", img));
                for c in node.children() {
                    self.inline(c, img, out);
                }
                out.push(span("]", img));
            }
            NodeValue::FootnoteReference(f) => {
                out.push(span(format!("[^{}]", f.name), self.styles.link));
            }
            _ => {
                for c in node.children() {
                    self.inline(c, style, out);
                }
            }
        }
    }

    /// Greedy word wrap of `runs` into rows of at most `width` columns
    /// including the prefix. CJK characters may break anywhere.
    fn wrap_runs(&mut self, runs: &[MdSpan], first: &[MdSpan], rest: &[MdSpan]) {
        let mut rows: Vec<Vec<MdSpan>> = Vec::new();
        let mut cur: Vec<MdSpan> = Vec::new();
        let mut cur_w = 0usize;
        let mut pending_space: Option<CellStyle> = None;
        let avail_for = |rows: &Vec<Vec<MdSpan>>| {
            let p = if rows.is_empty() { first } else { rest };
            self.width.saturating_sub(spans_width(p)).max(1)
        };

        for tok in tokenize(runs) {
            match tok {
                Token::Newline => {
                    rows.push(std::mem::take(&mut cur));
                    cur_w = 0;
                    pending_space = None;
                }
                Token::Space(style) => {
                    if cur_w > 0 {
                        pending_space = Some(style);
                    }
                }
                Token::Word(parts) => {
                    let w: usize = spans_width(&parts);
                    let avail = avail_for(&rows);
                    let sp = usize::from(pending_space.is_some());
                    if cur_w > 0 && cur_w + sp + w > avail {
                        rows.push(std::mem::take(&mut cur));
                        cur_w = 0;
                        pending_space = None;
                    }
                    if let Some(s) = pending_space.take() {
                        push_merged(&mut cur, " ", s);
                        cur_w += 1;
                    }
                    // A word longer than a whole row: split it by columns.
                    for part in parts {
                        for ch in part.text.chars() {
                            let cw = char_display_width(ch);
                            if cur_w > 0 && cur_w + cw > avail_for(&rows) {
                                rows.push(std::mem::take(&mut cur));
                                cur_w = 0;
                            }
                            let mut buf = [0u8; 4];
                            push_merged(&mut cur, ch.encode_utf8(&mut buf), part.style);
                            cur_w += cw;
                        }
                    }
                }
            }
        }
        if !cur.is_empty() || rows.is_empty() {
            rows.push(cur);
        }
        for (i, row) in rows.into_iter().enumerate() {
            let pfx = if i == 0 { first } else { rest };
            self.push_line(pfx, row, CellStyle::default());
        }
    }
}

enum Token {
    Newline,
    Space(CellStyle),
    /// A breakable unit: a run of non-space narrow characters (possibly
    /// spanning style changes) or a single wide character.
    Word(Vec<MdSpan>),
}

fn tokenize(runs: &[MdSpan]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut word: Vec<MdSpan> = Vec::new();
    let flush = |word: &mut Vec<MdSpan>, out: &mut Vec<Token>| {
        if !word.is_empty() {
            out.push(Token::Word(std::mem::take(word)));
        }
    };
    for run in runs {
        // Inline code keeps its spaces as part of the word background.
        let code = run.style.bg.is_some();
        for ch in run.text.chars() {
            if ch == '\n' {
                flush(&mut word, &mut out);
                out.push(Token::Newline);
            } else if ch.is_whitespace() && !code {
                flush(&mut word, &mut out);
                out.push(Token::Space(run.style));
            } else if char_display_width(ch) >= 2 {
                flush(&mut word, &mut out);
                out.push(Token::Word(vec![span(ch.to_string(), run.style)]));
            } else {
                let mut buf = [0u8; 4];
                push_merged(&mut word, ch.encode_utf8(&mut buf), run.style);
            }
        }
    }
    flush(&mut word, &mut out);
    out
}

fn push_merged(spans: &mut Vec<MdSpan>, text: &str, style: CellStyle) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
        return;
    }
    spans.push(span(text, style));
}

/// Split runs into rows of at most `width` columns, breaking anywhere.
fn hard_wrap(runs: &[MdSpan], width: usize) -> Vec<Vec<MdSpan>> {
    let mut rows = vec![Vec::new()];
    let mut w = 0usize;
    for run in runs {
        for ch in run.text.chars() {
            let cw = char_display_width(ch);
            if w > 0 && w + cw > width {
                rows.push(Vec::new());
                w = 0;
            }
            let mut buf = [0u8; 4];
            push_merged(
                rows.last_mut().unwrap(),
                ch.encode_utf8(&mut buf),
                run.style,
            );
            w += cw;
        }
    }
    rows
}

/// Truncate runs to `width` columns, ending with `…` when cut.
fn clip_runs(runs: &[MdSpan], width: usize) -> Vec<MdSpan> {
    if spans_width(runs) <= width {
        return runs.to_vec();
    }
    let mut out = Vec::new();
    let mut left = width.saturating_sub(1);
    for run in runs {
        if left == 0 {
            break;
        }
        let (t, used) = truncate_to_width(&run.text, left);
        if !t.is_empty() {
            out.push(span(t, run.style));
        }
        left -= used;
        if used < display_width(&run.text) {
            break;
        }
    }
    let style = runs.last().map(|r| r.style).unwrap_or_default();
    out.push(span("…", style));
    out
}

/// Shrink column widths to fit `budget`, taking from the widest first.
fn shrink_widths(widths: &mut [usize], budget: usize) {
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let Some((i, &w)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            return;
        };
        if w <= 1 {
            return;
        }
        widths[i] -= 1;
        total -= 1;
    }
}

/// Rendered row for source line `line`, interpolated inside its block: a
/// line halfway through a 10-line paragraph maps halfway through the
/// paragraph's rows. `total_lines` is the source's line count, used to size
/// the last block. Monotonic in `line`, so a preview scrolled by it moves
/// steadily instead of jumping at block boundaries.
pub fn row_for_source_pos(lines: &[MdLine], line: usize, total_lines: usize) -> usize {
    let end = lines.partition_point(|l| l.src_line <= line);
    let Some(start_src) = end.checked_sub(1).map(|i| lines[i].src_line) else {
        return 0;
    };
    let r0 = lines.partition_point(|l| l.src_line < start_src);
    let next_src = lines
        .get(end)
        .map(|l| l.src_line)
        .unwrap_or(total_lines.max(start_src + 1));
    let span_src = next_src.saturating_sub(start_src).max(1);
    let span_rows = end - r0;
    r0 + (line - start_src).min(span_src) * span_rows / span_src
}

/// Cache of rendered rows for one document at one width.
#[derive(Default)]
pub struct MarkdownCache {
    key: Option<CacheKey>,
    lines: Vec<MdLine>,
    /// Set when the last layout looked up local images: their files are
    /// re-checked (and a changed or newly created picture picked up) once
    /// this is older than [`IMAGE_RECHECK`].
    images_checked_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    content: u64,
    width: usize,
    theme: u64,
    image_generation: u64,
}

/// How often a layout that references local images re-checks the files.
const IMAGE_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

impl MarkdownCache {
    pub fn get_or_render(
        &mut self,
        src_lines: &[String],
        width: usize,
        theme: &Theme,
        base_dir: Option<&Path>,
    ) -> &[MdLine] {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        src_lines.hash(&mut h);
        base_dir.hash(&mut h);
        self.get_or_render_with(h.finish(), width, theme, base_dir, || src_lines.join("\n"))
    }

    /// Like [`MarkdownCache::get_or_render`] for callers that already have a
    /// cheap content key; it must cover everything that changes the output
    /// besides width, theme and `base_dir`'s images (e.g. a document id,
    /// edit version and file path). `src` is only called on a miss.
    pub fn get_or_render_with(
        &mut self,
        content_key: u64,
        width: usize,
        theme: &Theme,
        base_dir: Option<&Path>,
        src: impl FnOnce() -> String,
    ) -> &[MdLine] {
        let images_on = crate::ui::image::supports_kitty_graphics();
        let key = CacheKey {
            content: content_key,
            width,
            theme: theme.fingerprint(),
            // Re-lay out when a pending image finishes loading.
            image_generation: if images_on {
                crate::ui::image::virtual_images_generation()
            } else {
                0
            },
        };
        let recheck_images = self
            .images_checked_at
            .is_some_and(|at| at.elapsed() >= IMAGE_RECHECK);
        if self.key != Some(key) || recheck_images {
            let looked_up = std::cell::Cell::new(false);
            let lookup = |url: &str| {
                looked_up.set(true);
                kitty_image_lookup(base_dir, url)
            };
            let images: Option<ImageLookup> = if images_on { Some(&lookup) } else { None };
            self.lines = render_markdown_with_images(
                &src(),
                width,
                theme,
                LanguageRegistry::shared(),
                images,
                base_dir,
            );
            self.key = Some(key);
            self.images_checked_at = looked_up.get().then(std::time::Instant::now);
        }
        &self.lines
    }
}

/// Resolve a document image URL against `base_dir` and fetch it from the
/// placeholder image store (starting a background load on first sight).
/// Remote and data URLs are left as text.
fn kitty_image_lookup(base_dir: Option<&Path>, url: &str) -> Option<ImageInfo> {
    let url = url.trim();
    if url.is_empty() || url.contains("://") || url.starts_with("data:") {
        return None;
    }
    let url = url
        .split(['#', '?'])
        .next()
        .unwrap_or(url)
        .replace("%20", " ");
    let rel = Path::new(&url);
    let path = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        base_dir?.join(rel)
    };
    if !crate::ui::image::is_image_path(&path) {
        return None;
    }
    let (key, data) = crate::ui::image::virtual_image(&path)?;
    Some(ImageInfo {
        key,
        width: data.width,
        height: data.height,
    })
}

/// Paint one rendered row at (`x`, `y`), clipped to `width` columns, with
/// the rest of the row filled in the row's fill style.
pub fn paint_md_line(
    surface: &mut crate::ui::framework::surface::Surface,
    x: usize,
    y: usize,
    width: usize,
    line: &MdLine,
) {
    let mut col = 0usize;
    for span in &line.spans {
        if col >= width {
            break;
        }
        if span.placeholder {
            let mut cell = String::new();
            for ch in span.text.chars() {
                if ch == crate::ui::image::PLACEHOLDER && !cell.is_empty() {
                    if col >= width {
                        break;
                    }
                    surface.put_grapheme(x + col, y, &cell, &span.style);
                    col += 1;
                    cell.clear();
                }
                cell.push(ch);
            }
            if !cell.is_empty() && col < width {
                surface.put_grapheme(x + col, y, &cell, &span.style);
                col += 1;
            }
            continue;
        }
        let (visible, used) = truncate_to_width(&span.text, width - col);
        surface.put_str(x + col, y, visible, &span.style);
        col += used;
    }
    if col < width {
        surface.fill_region(x + col, y, width - col, ' ', &line.fill);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(src: &str, width: usize) -> Vec<String> {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        render_markdown(src, width, &theme, &langs)
            .iter()
            .map(|l| l.text())
            .collect()
    }

    #[test]
    fn headings_get_rules_and_markers() {
        let rows = render("# Title\n\n## Sub\n\n### Third\n", 40);
        assert_eq!(
            rows,
            vec![
                "# Title",
                "━━━━━━━",
                "",
                "## Sub",
                "──────",
                "",
                "### Third"
            ]
        );
    }

    #[test]
    fn heading_is_bold_accent() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lines = render_markdown("# Hi", 20, &theme, &langs);
        assert_eq!(lines[0].spans[0].text, "# ");
        assert!(lines[0].spans[1].style.bold);
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.ui.accent));
        // h1 sits on a faint band of its color across the whole row.
        let band = lines[0].spans[1].style.bg;
        assert!(band.is_some());
        assert_eq!(lines[0].fill.bg, band);
        assert_eq!(lines[1].fill.bg, None, "rule row has no band");
    }

    #[test]
    fn inline_styles_map_to_cell_attributes() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lines = render_markdown("a **b** *c* ~~d~~ `e`", 40, &theme, &langs);
        let find = |t: &str| {
            lines[0]
                .spans
                .iter()
                .find(|s| s.text == t)
                .unwrap_or_else(|| panic!("span {t:?} in {:?}", lines[0].spans))
                .style
        };
        assert!(find("b").bold);
        assert!(find("c").italic);
        assert!(find("d").crossed_out);
        assert!(find("e").bg.is_some());
        assert_eq!(lines[0].text(), "a b c d e");
    }

    #[test]
    fn paragraphs_word_wrap() {
        let rows = render("alpha beta gamma delta", 11);
        assert_eq!(rows, vec!["alpha beta", "gamma delta"]);
    }

    #[test]
    fn cjk_wraps_anywhere() {
        let rows = render("あいうえおかきく", 6);
        assert_eq!(rows, vec!["あいう", "えおか", "きく"]);
    }

    #[test]
    fn lists_bullets_numbers_and_tasks() {
        let rows = render(
            "- one\n- two\n  - nested\n\n1. a\n2. b\n\n- [ ] todo\n- [x] done\n",
            40,
        );
        assert_eq!(
            rows,
            vec![
                "• one",
                "• two",
                "  ◦ nested",
                "",
                "1. a",
                "2. b",
                "",
                "[ ] todo",
                "[x] done",
            ]
        );
    }

    #[test]
    fn list_item_continuation_is_indented() {
        let rows = render("- alpha beta gamma", 12);
        assert_eq!(rows, vec!["• alpha beta", "  gamma"]);
    }

    #[test]
    fn blockquote_has_bar_on_every_row() {
        let rows = render("> one\n>\n> two", 20);
        assert_eq!(rows, vec!["▎ one", "▎ ", "▎ two"]);
    }

    #[test]
    fn code_block_fills_background_and_highlights() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lines = render_markdown("```rust\nfn main() {}\n```\n", 30, &theme, &langs);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text(), " fn main() {}");
        assert!(lines[0].fill.bg.is_some());
        let fn_span = lines[0].spans.iter().find(|s| s.text == "fn").unwrap();
        assert!(fn_span.style.fg.is_some(), "keyword highlighted");
    }

    #[test]
    fn table_draws_box_and_aligns() {
        let rows = render("| a | bb |\n|---|---:|\n| ccc | d |\n", 40);
        assert_eq!(
            rows,
            vec![
                "┌─────┬────┐",
                "│ a   │ bb │",
                "├─────┼────┤",
                "│ ccc │  d │",
                "└─────┴────┘",
            ]
        );
    }

    #[test]
    fn table_shrinks_to_width() {
        let rows = render("| aaaaaaaaaa | bbbbbbbbbb |\n|---|---|\n| x | y |\n", 15);
        assert!(rows.iter().all(|r| display_width(r) <= 15), "{rows:?}");
        assert!(rows[1].contains('…'));
    }

    #[test]
    fn links_and_images_show_text() {
        let rows = render("see [docs](https://x) ![logo](a.png)", 40);
        assert_eq!(rows, vec!["see docs [image: logo]"]);
    }

    #[test]
    fn thematic_break_spans_width() {
        let rows = render("a\n\n---\n\nb", 5);
        assert_eq!(rows, vec!["a", "", "─────", "", "b"]);
    }

    #[test]
    fn rows_map_back_to_source_lines() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let src = "# T\n\npara\n\n```\na\nb\n```\n\n| x |\n|---|\n| y |\n";
        let lines = render_markdown(src, 30, &theme, &langs);
        let at = |text: &str| {
            lines
                .iter()
                .find(|l| l.text().contains(text))
                .unwrap_or_else(|| panic!("{text:?}"))
                .src_line
        };
        assert_eq!(at("T"), 0);
        assert_eq!(at("para"), 2);
        assert_eq!(at(" a"), 5);
        assert_eq!(at(" b"), 6);
        assert_eq!(at("│ y"), 11);
        let b_row = lines.iter().position(|l| l.text() == " b").unwrap();
        let total = src.lines().count();
        assert_eq!(row_for_source_pos(&lines, 6, total), b_row);
        // Monotonic: later source lines never map to earlier rows.
        let rows: Vec<usize> = (0..total)
            .map(|l| row_for_source_pos(&lines, l, total))
            .collect();
        assert!(rows.windows(2).all(|w| w[0] <= w[1]), "{rows:?}");
    }

    #[test]
    fn source_positions_interpolate_inside_blocks() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        // One 4-line paragraph wrapping to 8 rows at width 10.
        let src = "aaaa bbbb\ncccc dddd\neeee ffff\ngggg hhhh";
        let lines = render_markdown(src, 10, &theme, &langs);
        assert_eq!(lines.len(), 4);
        let lines = render_markdown(src, 5, &theme, &langs);
        assert_eq!(lines.len(), 8);
        let at = |l| row_for_source_pos(&lines, l, 4);
        assert_eq!((at(0), at(1), at(2), at(3)), (0, 2, 4, 6));
    }

    #[test]
    fn standalone_image_becomes_placeholder_rows() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lookup = |url: &str| {
            (url == "pic.png").then_some(ImageInfo {
                key: 77,
                width: 40,
                height: 20,
            })
        };
        let src = "before\n\n![alt](pic.png)\n\nafter ![x](pic.png)\n";
        let lines = render_markdown_with_images(src, 10, &theme, &langs, Some(&lookup), None);
        let image_rows: Vec<&MdLine> = lines.iter().filter(|l| l.image.is_some()).collect();
        // 40x20 px into 10 cols: 10 cols x 2.5 -> 2 rows (cells ~2:1).
        let id = crate::ui::image::sized_image_id(77, 10, 2);
        assert_eq!(
            image_rows[0].image,
            Some(MdImageRef {
                key: 77,
                id,
                cols: 10,
                rows: 2
            })
        );
        assert_eq!(image_rows.len(), 2);
        let row1 = &image_rows[1].spans[0];
        assert!(row1.placeholder);
        assert_eq!(row1.style.fg, Some(crate::ui::image::placeholder_color(id)));
        assert_eq!(
            row1.text,
            (0..10)
                .filter_map(|c| crate::ui::image::placeholder_cell(1, c))
                .collect::<String>()
        );
        assert_eq!(image_rows[0].src_line, 2);
        // An image inside running text stays text.
        let text: Vec<String> = lines.iter().map(MdLine::text).collect();
        assert!(text.iter().any(|t| t.contains("[image:")), "{text:?}");
        assert_eq!(image_rows.len(), 2, "inline image added no rows");
    }

    #[test]
    fn one_image_at_two_widths_gets_two_terminal_ids() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lookup = |_: &str| {
            Some(ImageInfo {
                key: 5,
                width: 400,
                height: 100,
            })
        };
        let image_at = |w: usize| {
            render_markdown_with_images("![a](p.png)", w, &theme, &langs, Some(&lookup), None)[0]
                .image
                .unwrap()
        };
        let (narrow, wide) = (image_at(20), image_at(40));
        assert_eq!((narrow.key, wide.key), (5, 5));
        assert_ne!(narrow.id, wide.id);
    }

    #[test]
    fn tabs_in_code_blocks_keep_highlights_aligned() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lines = render_markdown("```rust\n\tlet x = \"s\";\n```\n", 40, &theme, &langs);
        assert_eq!(lines[0].text(), "     let x = \"s\";");
        let find = |t: &str| lines[0].spans.iter().find(|s| s.text == t).map(|s| s.style);
        let keyword = find("let").expect("`let` is its own span");
        let string = find("\"s\"").expect("string literal is its own span");
        assert!(keyword.fg.is_some() && string.fg.is_some());
        assert_ne!(keyword.fg, string.fg);
    }

    #[test]
    fn table_too_narrow_for_borders_becomes_text() {
        let rows = render(
            "| a | b | c | d |\n|---|---|---|---|\n| 1 | 2 | 3 | 4 |\n",
            10,
        );
        assert!(rows.iter().all(|r| display_width(r) <= 10), "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains('┌')), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("1 │ 2")), "{rows:?}");
    }

    #[test]
    fn cache_relayouts_on_theme_change() {
        let mut cache = MarkdownCache::default();
        let src = vec!["# Hi".to_string()];
        let dark = Theme::dark();
        let fg_dark = cache.get_or_render(&src, 20, &dark, None)[0].spans[1]
            .style
            .fg;
        let light = Theme::gargo_light();
        let fg_light = cache.get_or_render(&src, 20, &light, None)[0].spans[1]
            .style
            .fg;
        assert_eq!(fg_dark, Some(dark.ui.accent));
        assert_eq!(fg_light, Some(light.ui.accent));
        assert_ne!(dark.fingerprint(), light.fingerprint());
    }

    #[test]
    fn unresolved_image_falls_back_to_text() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let lookup = |_: &str| None;
        let lines =
            render_markdown_with_images("![alt](a.png)", 20, &theme, &langs, Some(&lookup), None);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text(), "[image: alt]");
    }

    #[test]
    fn paint_writes_one_placeholder_grapheme_per_cell() {
        use crate::ui::framework::surface::Surface;
        let line = MdLine {
            spans: vec![
                span("> ", CellStyle::default()),
                MdSpan {
                    text: (0..3)
                        .filter_map(|c| crate::ui::image::placeholder_cell(0, c))
                        .collect(),
                    style: CellStyle::default(),
                    placeholder: true,
                },
            ],
            ..MdLine::default()
        };
        let mut surface = Surface::new(8, 1);
        paint_md_line(&mut surface, 0, 0, 4, &line);
        assert_eq!(surface.get(1, 0).symbol, " ");
        assert_eq!(
            surface.get(2, 0).symbol,
            crate::ui::image::placeholder_cell(0, 0).unwrap()
        );
        assert_eq!(
            surface.get(3, 0).symbol,
            crate::ui::image::placeholder_cell(0, 1).unwrap()
        );
        // Clipped at the 4-column width.
        assert_eq!(surface.get(4, 0).symbol, " ");
    }

    fn link_url_at(lines: &[MdLine], text: &str) -> Option<String> {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.text.contains(text))
            .and_then(|s| s.style.link)
            .map(|id| id.url().to_string())
    }

    #[test]
    fn links_carry_osc8_targets() {
        let theme = Theme::dark();
        let langs = LanguageRegistry::new();
        let src = "[web](https://example.com/a b) [rel](docs/guide.md#x) [anchor](#top) \
                   [js](javascript:alert(1)) <https://auto.example>";
        let lines =
            render_markdown_with_images(src, 200, &theme, &langs, None, Some(Path::new("/repo")));
        // comrak keeps `https://example.com/a b` out (space ends the dest),
        // so check the plain cases precisely.
        assert_eq!(
            link_url_at(&lines, "rel").as_deref(),
            Some("file:///repo/docs/guide.md")
        );
        assert_eq!(link_url_at(&lines, "anchor"), None);
        assert_eq!(link_url_at(&lines, "js"), None);
        assert_eq!(
            link_url_at(&lines, "auto.example").as_deref(),
            Some("https://auto.example")
        );
    }

    #[test]
    fn hyperlink_targets_are_sanitized() {
        assert_eq!(
            hyperlink_target("https://例え.jp/パス", None).as_deref(),
            Some("https://%E4%BE%8B%E3%81%88.jp/%E3%83%91%E3%82%B9")
        );
        assert_eq!(
            hyperlink_target("mailto:a@b.c", None).as_deref(),
            Some("mailto:a@b.c")
        );
        assert_eq!(hyperlink_target("other.md", None), None);
        assert_eq!(
            hyperlink_target("/abs/my%20file.md", None).as_deref(),
            Some("file:///abs/my%20file.md")
        );
        assert!(crate::ui::framework::style::LinkId::intern("https://x/\x1b]8;;").is_none());
    }

    #[test]
    fn heading_levels_get_distinct_default_styles() {
        let theme = Theme::gargo_dark();
        let langs = LanguageRegistry::new();
        let lines = render_markdown(
            "# A\n\n## B\n\n### C\n\n#### D\n\n###### F",
            30,
            &theme,
            &langs,
        );
        let style_of = |t: &str| {
            lines
                .iter()
                .flat_map(|l| &l.spans)
                .find(|s| s.text == t)
                .map(|s| s.style)
                .unwrap()
        };
        assert_eq!(style_of("A").fg, Some(theme.ui.accent));
        assert_eq!(style_of("C").fg, Some(theme.ui.info));
        assert_eq!(style_of("D").fg, Some(theme.ui.warning));
        assert!(style_of("F").italic);
        let texts: Vec<String> = lines.iter().map(MdLine::text).collect();
        assert_eq!(texts[1], "━━━");
        assert_eq!(texts[4], "────");
        assert_eq!(texts[6], "### C");
    }

    #[test]
    fn heading_config_overrides_apply() {
        let mut theme = Theme::gargo_dark();
        theme.markdown.h2 = crate::config::MarkdownHeadingConfig {
            fg: Some("#ff0000".into()),
            bg: Some("#000080".into()),
            underline: Some(true),
            marker: Some("▍ ".into()),
            rule: Some("double".into()),
            rule_full_width: Some(true),
            margin_top: Some(1),
            margin_bottom: Some(1),
            ..Default::default()
        };
        theme.markdown.h3.rule = Some("=".into());
        let langs = LanguageRegistry::new();
        let lines = render_markdown("text\n\n## Title\n\n### Sub\n\nbody", 12, &theme, &langs);
        let texts: Vec<String> = lines.iter().map(MdLine::text).collect();
        assert_eq!(
            texts,
            vec![
                "text",
                "",
                "",
                "▍ Title",
                "════════════",
                "",
                "",
                "### Sub",
                "=======",
                "body"
            ]
        );
        let title = lines[3].spans.iter().find(|s| s.text == "Title").unwrap();
        assert_eq!(title.style.fg, Some(Color::Rgb { r: 255, g: 0, b: 0 }));
        assert!(title.style.underlined);
        assert_eq!(
            lines[3].fill.bg,
            Some(Color::Rgb {
                r: 0,
                g: 0,
                b: 0x80
            })
        );
    }

    #[test]
    fn task_states_and_styles() {
        let src = "- [ ] open\n- [x] done\n- [-] doing\n- [WAIT] text";
        let langs = LanguageRegistry::new();
        let mut theme = Theme::gargo_dark();
        let texts = |theme: &Theme| -> Vec<String> {
            render_markdown(src, 30, theme, &langs)
                .iter()
                .map(MdLine::text)
                .collect()
        };
        assert_eq!(
            texts(&theme),
            vec!["[ ] open", "[x] done", "[-] doing", "• [WAIT] text"]
        );
        let lines = render_markdown(src, 30, &theme, &langs);
        assert_eq!(lines[1].spans[0].style.fg, Some(theme.ui.git_added));
        assert_eq!(lines[2].spans[0].style.fg, Some(theme.ui.warning));
        theme.markdown.task_style = Some("check".into());
        assert_eq!(
            texts(&theme),
            vec!["○ open", "✓ done", "◐ doing", "• [WAIT] text"]
        );
    }

    #[test]
    fn content_follows_heading_without_gap() {
        let rows = render("## A\ntext\n\n## B\n\n## C\n- item", 20);
        assert_eq!(
            rows,
            vec![
                "## A",
                "────",
                "text",
                "",
                "## B",
                "────",
                "",
                "## C",
                "────",
                "• item"
            ]
        );
    }

    #[test]
    fn heading_band_can_be_turned_off() {
        let mut theme = Theme::gargo_dark();
        theme.markdown.h1.bg = Some("none".into());
        let langs = LanguageRegistry::new();
        let lines = render_markdown("# Hi\n\n### Sub", 20, &theme, &langs);
        assert_eq!(lines[0].fill.bg, None);
        assert_eq!(lines[0].spans[1].style.bg, None);
        let sub = lines.iter().find(|l| l.text() == "### Sub").unwrap();
        assert_eq!(sub.fill.bg, None, "h3 has no band by default");
    }

    #[test]
    fn code_text_is_colored_unless_highlighted() {
        let mut theme = Theme::gargo_dark();
        let green = theme.style_for_capture("string").and_then(|s| s.fg);
        assert!(green.is_some());
        let langs = LanguageRegistry::new();
        let src = "use `cargo test` here\n\n```\nplain block\n```\n\n```rust\nlet x = 1;\n```";
        let lines = render_markdown(src, 40, &theme, &langs);
        let find = |lines: &[MdLine], t: &str| {
            lines
                .iter()
                .flat_map(|l| &l.spans)
                .find(|s| s.text.contains(t))
                .map(|s| s.style)
                .unwrap()
        };
        assert_eq!(find(&lines, "cargo test").fg, green);
        assert_eq!(find(&lines, "plain block").fg, green);
        // Highlighted code keeps its token colors; plain text in it stays default.
        assert_ne!(find(&lines, "let").fg, green);
        theme.markdown.code_fg = Some("none".into());
        let lines = render_markdown(src, 40, &theme, &langs);
        assert_eq!(find(&lines, "cargo test").fg, None);
    }

    #[test]
    fn markdown_paths() {
        assert!(is_markdown_path(std::path::Path::new("README.md")));
        assert!(is_markdown_path(std::path::Path::new("a.MARKDOWN")));
        assert!(!is_markdown_path(std::path::Path::new("a.rs")));
    }
}
