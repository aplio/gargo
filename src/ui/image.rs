use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use base64::Engine;
use crossterm::cursor::MoveTo;
use crossterm::queue;
use image::imageops::FilterType;

#[derive(Debug, Clone)]
pub struct ImageRenderRequest {
    pub key: PathBuf,
    pub col: u16,
    pub row: u16,
    pub cell_cols: u16,
    pub cell_rows: u16,
    pub data: Arc<EncodedImage>,
}

/// Compute cell dimensions for an image so it fits within `(max_cols, max_rows)`
/// while preserving aspect ratio, using the terminal's measured cell shape
/// ([`cell_aspect_ratio`]).
pub fn fit_cells(img_w: u32, img_h: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    fit_cells_with_ratio(img_w, img_h, max_cols, max_rows, cell_aspect_ratio())
}

/// [`fit_cells`] for a given cell height/width ratio.
pub fn fit_cells_with_ratio(
    img_w: u32,
    img_h: u32,
    max_cols: u16,
    max_rows: u16,
    cell_ratio: f64,
) -> (u16, u16) {
    if img_w == 0 || img_h == 0 || max_cols == 0 || max_rows == 0 {
        return (max_cols.max(1), max_rows.max(1));
    }
    let avail_w = max_cols as f64;
    let avail_h = max_rows as f64 * cell_ratio;
    let scale = (avail_w / img_w as f64).min(avail_h / img_h as f64);
    let cols = (img_w as f64 * scale).floor().max(1.0) as u16;
    let rows = (img_h as f64 * scale / cell_ratio).floor().max(1.0) as u16;
    (cols.min(max_cols), rows.min(max_rows))
}

/// Height/width of one terminal cell, from the window's pixel size
/// (`TIOCGWINSZ`). Falls back to 2.0 (typical monospace) when the terminal
/// doesn't report pixels. Measured once: the shape of a cell doesn't change
/// with the window size.
pub fn cell_aspect_ratio() -> f64 {
    const FALLBACK: f64 = 2.0;
    if cfg!(test) {
        return FALLBACK;
    }
    static CACHED: OnceLock<f64> = OnceLock::new();
    *CACHED.get_or_init(|| {
        crossterm::terminal::window_size()
            .ok()
            .and_then(|ws| cell_ratio_from_pixels(ws.columns, ws.rows, ws.width, ws.height))
            .unwrap_or(FALLBACK)
    })
}

fn cell_ratio_from_pixels(cols: u16, rows: u16, px_w: u16, px_h: u16) -> Option<f64> {
    if cols == 0 || rows == 0 || px_w == 0 || px_h == 0 {
        return None;
    }
    let ratio = (f64::from(px_h) / f64::from(rows)) / (f64::from(px_w) / f64::from(cols));
    (0.8..=4.0).contains(&ratio).then_some(ratio)
}

pub fn is_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
    )
}

pub fn supports_kitty_graphics() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| kitty_graphics_from_env(&|name| std::env::var(name).ok()))
}

/// Capability decision from environment variables (`var` reads one).
fn kitty_graphics_from_env(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let flag = |name: &str| var(name).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if flag("GARGO_DISABLE_IMAGES") {
        return false;
    }
    if flag("GARGO_FORCE_IMAGES") {
        return true;
    }
    let set = |name: &str| var(name).is_some();
    let term = var("TERM").unwrap_or_default();
    let term_program = var("TERM_PROGRAM").unwrap_or_default();
    // Rex (libghostty based) keeps TERM=xterm-256color, so it is recognized
    // by its own variables.
    let rex = term_program.eq_ignore_ascii_case("rex")
        || term.contains("rex")
        || set("REX_BLOCK")
        || set("REX_SESSION");
    rex || set("KITTY_WINDOW_ID")
        || term.contains("kitty")
        || term.contains("ghostty")
        || term_program.eq_ignore_ascii_case("ghostty")
        || term_program.eq_ignore_ascii_case("wezterm")
        || set("WEZTERM_PANE")
        || set("GHOSTTY_RESOURCES_DIR")
        || set("GHOSTTY_BIN_DIR")
}

fn in_tmux() -> bool {
    std::env::var("TMUX").is_ok()
}

pub fn debug_log(msg: &str) {
    if std::env::var("GARGO_LOG_IMAGES").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/gargo-images.log")
    {
        let _ = writeln!(f, "{msg}");
    }
}

#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub fn load_and_encode(path: &Path, max_dim: u32) -> Option<EncodedImage> {
    let reader = match image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
        Ok(r) => r,
        Err(e) => {
            debug_log(&format!("load_and_encode: open {:?} failed: {}", path, e));
            return None;
        }
    };
    let img = match reader.decode() {
        Ok(i) => i,
        Err(e) => {
            debug_log(&format!("load_and_encode: decode {:?} failed: {}", path, e));
            return None;
        }
    };
    let (w, h) = (img.width(), img.height());
    let resized = if w > max_dim || h > max_dim {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };
    let (rw, rh) = (resized.width(), resized.height());
    let mut buf = Vec::new();
    if let Err(e) = resized.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png) {
        debug_log(&format!("load_and_encode: encode {:?} failed: {}", path, e));
        return None;
    }
    debug_log(&format!(
        "load_and_encode: {:?} -> {}x{} ({} png bytes)",
        path,
        rw,
        rh,
        buf.len()
    ));
    Some(EncodedImage {
        png: buf,
        width: rw,
        height: rh,
    })
}

/// Wrap a Kitty graphics protocol payload (the bytes between `\x1b_G…\x1b\\`)
/// in a tmux DCS passthrough envelope when running inside tmux. The caller
/// provides the inner sequence including its leading ESC and trailing ESC `\`.
fn wrap_for_tmux(inner: &str) -> String {
    if !in_tmux() {
        return inner.to_string();
    }
    // tmux passthrough: \x1bPtmux;<doubled ESC>...<doubled ESC>\x1b\\
    let doubled = inner.replace('\x1b', "\x1b\x1b");
    format!("\x1bPtmux;{doubled}\x1b\\")
}

/// Emit a Kitty graphics protocol APC sequence rendering `image` at the
/// given cell position, sized to fit `cell_cols` x `cell_rows` cells.
/// `image_id` is used for later deletion or replacement.
pub fn emit_kitty_image<W: Write>(
    stdout: &mut W,
    image_id: u32,
    col: u16,
    row: u16,
    cell_cols: u16,
    cell_rows: u16,
    image: &EncodedImage,
) -> io::Result<()> {
    queue!(stdout, MoveTo(col, row))?;

    let b64 = base64::engine::general_purpose::STANDARD.encode(&image.png);
    let bytes = b64.as_bytes();
    const CHUNK: usize = 4096;
    let total = bytes.len();
    let mut offset = 0;
    let mut first = true;

    debug_log(&format!(
        "emit_kitty_image id={} col={} row={} cells={}x{} png_bytes={} b64_bytes={} tmux={}",
        image_id,
        col,
        row,
        cell_cols,
        cell_rows,
        image.png.len(),
        total,
        in_tmux()
    ));

    while offset < total {
        let end = (offset + CHUNK).min(total);
        let is_last = end == total;
        let m = if is_last { 0 } else { 1 };
        let chunk_data = std::str::from_utf8(&bytes[offset..end]).unwrap_or("");

        let inner = if first {
            first = false;
            format!(
                "\x1b_Gf=100,a=T,i={},c={},r={},q=2,m={};{}\x1b\\",
                image_id, cell_cols, cell_rows, m, chunk_data
            )
        } else {
            format!("\x1b_Gm={};{}\x1b\\", m, chunk_data)
        };
        let payload = wrap_for_tmux(&inner);
        stdout.write_all(payload.as_bytes())?;
        offset = end;
    }

    Ok(())
}

/// Remove the direct-placement preview image (id 1). Scoped to that id so
/// Markdown placeholder images, which live on in the terminal and are
/// referenced by cells, survive.
pub fn clear_kitty_images<W: Write>(stdout: &mut W) -> io::Result<()> {
    let inner = "\x1b_Ga=d,d=I,i=1,q=2\x1b\\";
    let payload = wrap_for_tmux(inner);
    stdout.write_all(payload.as_bytes())
}

pub fn delete_kitty_image_by_id<W: Write>(stdout: &mut W, image_id: u32) -> io::Result<()> {
    let inner = format!("\x1b_Ga=d,d=i,i={image_id},q=2\x1b\\");
    let payload = wrap_for_tmux(&inner);
    stdout.write_all(payload.as_bytes())
}

// ---------------------------------------------------------------------------
// Kitty Unicode placeholders (virtual placements).
//
// An image transmitted with `U=1` is shown wherever the terminal finds cells
// holding U+10EEEE whose foreground color encodes the image id and whose two
// combining marks encode the cell's row and column inside the image. Those
// cells are ordinary text to us: they scroll, clip and get overdrawn like any
// other cell, which is what lets images live inside scrolling Markdown.
// ---------------------------------------------------------------------------

/// The placeholder base character.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Row/column diacritics, from kitty's `gen/rowcolumn-diacritics.txt`: the
/// mark at index `n` encodes row or column `n`.
pub const PLACEHOLDER_DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

/// Largest number of rows or columns a placeholder grid can address.
pub const PLACEHOLDER_MAX_CELLS: usize = PLACEHOLDER_DIACRITICS.len();

/// The grapheme for cell (`row`, `col`) of a placeholder grid. Both
/// diacritics are always written so a cell redrawn on its own (the diff
/// renderer only repaints changed cells) still resolves to the right tile.
pub fn placeholder_cell(row: usize, col: usize) -> Option<String> {
    let r = *PLACEHOLDER_DIACRITICS.get(row)?;
    let c = *PLACEHOLDER_DIACRITICS.get(col)?;
    let mut s = String::with_capacity(12);
    s.push(PLACEHOLDER);
    s.push(r);
    s.push(c);
    Some(s)
}

/// Foreground color carrying `id` (24-bit, so ids stay below 2^24).
pub fn placeholder_color(id: u32) -> crossterm::style::Color {
    crossterm::style::Color::Rgb {
        r: ((id >> 16) & 0xff) as u8,
        g: ((id >> 8) & 0xff) as u8,
        b: (id & 0xff) as u8,
    }
}

/// Image id encoded by a placeholder foreground color.
pub fn placeholder_id(color: crossterm::style::Color) -> Option<u32> {
    match color {
        crossterm::style::Color::Rgb { r, g, b } => {
            Some((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
        }
        _ => None,
    }
}

/// Identifies one version of an image file (path, modification time and
/// size), so a replaced file gets a new key and is loaded and sent afresh.
pub type ImageKey = u64;

/// Terminal image id for `key` laid out at `cols` x `rows` cells: 24-bit,
/// never 0 (invalid) or 1 (the explorer's direct-placement image). Each size
/// gets its own id, so two panes showing one picture at different widths
/// never fight over a single placement.
pub fn sized_image_id(key: ImageKey, cols: u16, rows: u16) -> u32 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (key, cols, rows).hash(&mut h);
    (h.finish() % ((1 << 24) - 2)) as u32 + 2
}

/// Transmit `image` and create its virtual placement (`p=1`) sized
/// `cols` x `rows` cells. Ids are per size ([`sized_image_id`]), so one
/// placement per image is all a placeholder cell can refer to.
pub fn transmit_virtual_image<W: Write>(
    stdout: &mut W,
    id: u32,
    cols: u16,
    rows: u16,
    image: &EncodedImage,
) -> io::Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(&image.png);
    let bytes = b64.as_bytes();
    const CHUNK: usize = 4096;
    let mut offset = 0;
    let mut first = true;
    while first || offset < bytes.len() {
        let end = (offset + CHUNK).min(bytes.len());
        let m = u8::from(end < bytes.len());
        let chunk = std::str::from_utf8(&bytes[offset..end]).unwrap_or("");
        let inner = if first {
            format!("\x1b_Gf=100,a=T,U=1,i={id},p=1,c={cols},r={rows},q=2,m={m};{chunk}\x1b\\")
        } else {
            format!("\x1b_Gm={m};{chunk}\x1b\\")
        };
        stdout.write_all(wrap_for_tmux(&inner).as_bytes())?;
        first = false;
        offset = end;
    }
    debug_log(&format!(
        "transmit_virtual_image id={id} cells={cols}x{rows} png_bytes={}",
        image.png.len()
    ));
    Ok(())
}

/// Free a placeholder image (and its placement) in the terminal.
pub fn delete_virtual_image<W: Write>(stdout: &mut W, id: u32) -> io::Result<()> {
    let inner = format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
    stdout.write_all(wrap_for_tmux(&inner).as_bytes())
}

/// Modification time and size of a file, or `None` when it can't be read.
type FileStamp = Option<(Option<std::time::SystemTime>, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn image_key(path: &Path, stamp: &FileStamp) -> ImageKey {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (path, stamp).hash(&mut h);
    h.finish()
}

/// Decoded placeholder images. Images load on background threads;
/// `generation` bumps whenever one finishes so cached layouts re-render.
#[derive(Default)]
struct VirtualImageStore {
    by_path: std::collections::HashMap<PathBuf, VirtualSlot>,
    by_key: std::collections::HashMap<ImageKey, Arc<EncodedImage>>,
    generation: u64,
}

struct VirtualSlot {
    /// File state this slot describes; a different stamp means the file was
    /// created, replaced or removed since, and the slot is stale.
    stamp: FileStamp,
    state: VirtualState,
}

enum VirtualState {
    Loading,
    Ready(ImageKey, Arc<EncodedImage>),
    Failed,
}

fn virtual_store() -> &'static std::sync::Mutex<VirtualImageStore> {
    static STORE: OnceLock<std::sync::Mutex<VirtualImageStore>> = OnceLock::new();
    STORE.get_or_init(Default::default)
}

/// The decoded image at `path` with its content key, or `None` while it
/// loads or when it can't be decoded. A file that appears, changes or
/// disappears after a lookup is picked up by the next lookup.
pub fn virtual_image(path: &Path) -> Option<(ImageKey, Arc<EncodedImage>)> {
    let stamp = file_stamp(path);
    let mut store = virtual_store().lock().ok()?;
    if let Some(slot) = store.by_path.get(path)
        && slot.stamp == stamp
    {
        return match &slot.state {
            VirtualState::Ready(key, data) => Some((*key, data.clone())),
            _ => None,
        };
    }
    // New or stale: drop the old decode and load the current file.
    if let Some(VirtualSlot {
        state: VirtualState::Ready(old, _),
        ..
    }) = store.by_path.remove(path)
    {
        store.by_key.remove(&old);
    }
    if stamp.is_none() {
        store.by_path.insert(
            path.to_path_buf(),
            VirtualSlot {
                stamp,
                state: VirtualState::Failed,
            },
        );
        return None;
    }
    store.by_path.insert(
        path.to_path_buf(),
        VirtualSlot {
            stamp,
            state: VirtualState::Loading,
        },
    );
    drop(store);
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let loaded = load_and_encode(&path, 1024).map(Arc::new);
        let Ok(mut store) = virtual_store().lock() else {
            return;
        };
        // The file changed again while decoding: a newer load owns the slot.
        if store
            .by_path
            .get(&path)
            .is_none_or(|slot| slot.stamp != stamp)
        {
            return;
        }
        let state = match loaded {
            Some(data) => {
                let key = image_key(&path, &stamp);
                store.by_key.insert(key, data.clone());
                VirtualState::Ready(key, data)
            }
            None => VirtualState::Failed,
        };
        store.by_path.insert(path, VirtualSlot { stamp, state });
        store.generation += 1;
    });
    None
}

/// Data of a loaded placeholder image by content key.
pub fn virtual_image_data(key: ImageKey) -> Option<Arc<EncodedImage>> {
    virtual_store().lock().ok()?.by_key.get(&key).cloned()
}

/// Bumps each time a placeholder image finishes loading.
pub fn virtual_images_generation() -> u64 {
    virtual_store().lock().map(|s| s.generation).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn detects_image_extensions() {
        assert!(is_image_path(Path::new("a.png")));
        assert!(is_image_path(Path::new("a.PNG")));
        assert!(is_image_path(Path::new("a.jpg")));
        assert!(is_image_path(Path::new("a.jpeg")));
        assert!(is_image_path(Path::new("a.webp")));
        assert!(!is_image_path(Path::new("a.txt")));
        assert!(!is_image_path(Path::new("noext")));
    }

    #[test]
    fn kitty_graphics_detection() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        let detect =
            |pairs: &'static [(&'static str, &'static str)]| kitty_graphics_from_env(&env(pairs));
        // Rex keeps a generic TERM.
        assert!(detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "rex")
        ]));
        assert!(detect(&[("TERM", "xterm-rex")]));
        assert!(detect(&[
            ("TERM", "xterm-256color"),
            ("REX_BLOCK", "block:1")
        ]));
        assert!(detect(&[("REX_SESSION", "s")]));
        assert!(detect(&[("TERM", "xterm-kitty")]));
        assert!(detect(&[("TERM_PROGRAM", "WezTerm")]));
        assert!(!detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal")
        ]));
        assert!(!detect(&[
            ("TERM_PROGRAM", "rex"),
            ("GARGO_DISABLE_IMAGES", "1")
        ]));
        assert!(detect(&[("TERM", "dumb"), ("GARGO_FORCE_IMAGES", "true")]));
    }

    #[test]
    fn cell_ratio_from_window_pixels() {
        // 100x40 cells over 800x800 px: 8x20 px cells.
        assert_eq!(cell_ratio_from_pixels(100, 40, 800, 800), Some(2.5));
        assert_eq!(cell_ratio_from_pixels(100, 40, 0, 0), None);
        assert_eq!(
            cell_ratio_from_pixels(100, 40, 800, 100),
            None,
            "implausible"
        );
        assert_eq!(fit_cells_with_ratio(100, 100, 10, 10, 1.0), (10, 10));
        assert_eq!(fit_cells_with_ratio(100, 100, 10, 10, 2.0), (10, 5));
    }

    #[test]
    fn virtual_image_reloads_when_the_file_changes() {
        let dir = std::env::temp_dir().join("gargo_test_virtual_image_reload");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pic.png");
        let wait = |path: &Path| {
            for _ in 0..500 {
                if let Some(found) = virtual_image(path) {
                    return Some(found);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            None
        };
        // Missing file: no image, but a later write is picked up.
        assert!(virtual_image(&path).is_none());
        image::RgbImage::new(4, 2).save(&path).unwrap();
        let (key1, data1) = wait(&path).expect("loads once created");
        assert_eq!((data1.width, data1.height), (4, 2));
        image::RgbImage::new(6, 3).save(&path).unwrap();
        let (key2, data2) = wait(&path).expect("reloads after change");
        assert_ne!(key1, key2);
        assert_eq!((data2.width, data2.height), (6, 3));
        assert!(virtual_image_data(key1).is_none(), "old decode dropped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn placeholder_diacritics_are_distinct_zero_width_marks() {
        use unicode_width::UnicodeWidthChar;
        let set: std::collections::HashSet<char> = PLACEHOLDER_DIACRITICS.iter().copied().collect();
        assert_eq!(set.len(), 297);
        assert_eq!(PLACEHOLDER_DIACRITICS[0], '\u{0305}');
        assert_eq!(PLACEHOLDER_DIACRITICS[296], '\u{1D244}');
        for ch in PLACEHOLDER_DIACRITICS {
            assert_eq!(UnicodeWidthChar::width(ch), Some(0), "{ch:?}");
        }
    }

    #[test]
    fn placeholder_cell_is_one_column_wide() {
        let cell = placeholder_cell(2, 5).unwrap();
        assert_eq!(unicode_width::UnicodeWidthStr::width(cell.as_str()), 1);
        let chars: Vec<char> = cell.chars().collect();
        assert_eq!(
            chars,
            vec![
                PLACEHOLDER,
                PLACEHOLDER_DIACRITICS[2],
                PLACEHOLDER_DIACRITICS[5]
            ]
        );
        assert!(placeholder_cell(297, 0).is_none());
    }

    #[test]
    fn placeholder_color_round_trips_id() {
        for id in [2u32, 0x00ab_cdef, (1 << 24) - 1] {
            assert_eq!(placeholder_id(placeholder_color(id)), Some(id));
        }
        let id = sized_image_id(7, 10, 4);
        assert!((2..(1 << 24)).contains(&id));
        assert_ne!(id, sized_image_id(7, 12, 5), "sizes get distinct ids");
    }

    #[test]
    fn transmit_uses_unicode_placeholder_placement() {
        let img = EncodedImage {
            png: vec![1, 2, 3],
            width: 1,
            height: 1,
        };
        let mut out = Vec::new();
        transmit_virtual_image(&mut out, 42, 10, 4, &img).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("a=T,U=1,i=42,p=1,c=10,r=4"), "{s}");
        let mut out = Vec::new();
        delete_virtual_image(&mut out, 42).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("a=d,d=I,i=42"));
    }
}
