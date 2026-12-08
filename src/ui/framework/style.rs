use std::io::{self, Write};

use crossterm::{
    queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underlined: bool,
    pub slow_blink: bool,
    pub rapid_blink: bool,
    pub reverse: bool,
    pub hidden: bool,
    pub crossed_out: bool,
    /// OSC 8 hyperlink target for the cell. Not a visual attribute: the
    /// diff renderer wraps runs of cells sharing it in a hyperlink.
    pub link: Option<LinkId>,
}

/// Interned hyperlink URL, so [`CellStyle`] stays `Copy`. Ids are never
/// freed; a session sees few distinct link targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkId(std::num::NonZeroU32);

#[derive(Default)]
struct LinkTable {
    ids: std::collections::HashMap<std::sync::Arc<str>, LinkId>,
    urls: Vec<std::sync::Arc<str>>,
}

fn link_table() -> &'static std::sync::Mutex<LinkTable> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<LinkTable>> = std::sync::OnceLock::new();
    TABLE.get_or_init(Default::default)
}

impl LinkId {
    /// Intern `url`. Returns `None` for URLs that are unsafe to put inside an
    /// escape sequence (control characters) or unreasonably long.
    pub fn intern(url: &str) -> Option<Self> {
        if url.is_empty() || url.len() > 4096 || url.chars().any(|c| c.is_control()) {
            return None;
        }
        let mut table = link_table().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = table.ids.get(url) {
            return Some(*id);
        }
        let next = u32::try_from(table.urls.len() + 1).ok()?;
        let id = LinkId(std::num::NonZeroU32::new(next)?);
        let url: std::sync::Arc<str> = url.into();
        table.urls.push(url.clone());
        table.ids.insert(url, id);
        Some(id)
    }

    pub fn url(self) -> std::sync::Arc<str> {
        let table = link_table().lock().unwrap_or_else(|e| e.into_inner());
        table.urls[self.0.get() as usize - 1].clone()
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

pub fn apply_style<W: Write>(writer: &mut W, style: CellStyle) -> io::Result<()> {
    reset_style(writer)?;

    if let Some(fg) = style.fg {
        queue!(writer, SetForegroundColor(fg))?;
    }
    if let Some(bg) = style.bg {
        queue!(writer, SetBackgroundColor(bg))?;
    }

    if style.bold {
        queue!(writer, SetAttribute(Attribute::Bold))?;
    }
    if style.dim {
        queue!(writer, SetAttribute(Attribute::Dim))?;
    }
    if style.italic {
        queue!(writer, SetAttribute(Attribute::Italic))?;
    }
    if style.underlined {
        queue!(writer, SetAttribute(Attribute::Underlined))?;
    }
    if style.slow_blink {
        queue!(writer, SetAttribute(Attribute::SlowBlink))?;
    }
    if style.rapid_blink {
        queue!(writer, SetAttribute(Attribute::RapidBlink))?;
    }
    if style.reverse {
        queue!(writer, SetAttribute(Attribute::Reverse))?;
    }
    if style.hidden {
        queue!(writer, SetAttribute(Attribute::Hidden))?;
    }
    if style.crossed_out {
        queue!(writer, SetAttribute(Attribute::CrossedOut))?;
    }

    Ok(())
}

pub fn reset_style<W: Write>(writer: &mut W) -> io::Result<()> {
    queue!(writer, SetAttribute(Attribute::Reset), ResetColor)
}
