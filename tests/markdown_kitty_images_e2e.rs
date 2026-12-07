//! E2E: on kitty-capable terminals, a standalone `![alt](pic.png)` in a
//! Markdown preview is drawn with kitty Unicode placeholders — the image is
//! transmitted once as a virtual placement and the preview cells carry
//! U+10EEEE with the image id in their foreground color.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gargo::config::Config;
use gargo::core::editor::Editor;
use gargo::input::chord::KeyState;
use gargo::syntax::theme::Theme;
use gargo::ui::framework::component::RenderContext;
use gargo::ui::framework::compositor::Compositor;
use gargo::ui::image::{PLACEHOLDER, placeholder_color};
use gargo::ui::overlays::explorer::Explorer;

const COLS: usize = 120;
const ROWS: usize = 30;

mod support;

fn frame(compositor: &mut Compositor, editor: &Editor, root: &Path) -> String {
    let config = Config::default();
    let theme = Theme::dark();
    let key_state = KeyState::Normal;
    let ctx = RenderContext::new(
        COLS, ROWS, editor, &theme, &key_state, &config, root, false, false,
    );
    let mut out = Vec::new();
    compositor.render(&ctx, &mut out).expect("render");
    String::from_utf8_lossy(&out).into_owned()
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    // Both tests share the process-wide capability cache; force it on.
    // SAFETY: set before any render reads it; tests only ever set it to "1".
    unsafe { std::env::set_var("GARGO_FORCE_IMAGES", "1") };
    let dir = std::env::temp_dir().join(format!("gargo_e2e_md_kitty_{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("img")).unwrap();
    let pic = dir.join("img").join("pic.png");
    image::RgbImage::from_pixel(160, 20, image::Rgb([200, 30, 30]))
        .save(&pic)
        .unwrap();
    std::fs::write(
        dir.join("doc.md"),
        "# Pics\n\n![red box](img/pic.png)\n\nafter the image\n",
    )
    .unwrap();
    (dir, pic)
}

/// Render until the background image load lands and placeholders show up.
fn render_until_placeholders(
    compositor: &mut Compositor,
    editor: &Editor,
    root: &Path,
) -> (String, String) {
    let mut all = String::new();
    let mut screen = vec![vec![' '; COLS]; ROWS];
    for _ in 0..300 {
        let f = frame(compositor, editor, root);
        all.push_str(&f);
        let text =
            support::render_snapshot::apply_ansi_to_screen(&mut screen, f.as_bytes(), COLS, ROWS)
                .join("\n");
        if f.contains(PLACEHOLDER) {
            return (all, text);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no placeholder cells rendered; last output:\n{all}");
}

/// Id of the (single) image transmitted as a virtual placement.
fn transmitted_id(all: &str) -> u32 {
    let start = all
        .find("a=T,U=1,i=")
        .expect("image not transmitted as a virtual placement")
        + "a=T,U=1,i=".len();
    let digits: String = all[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap()
}

fn assert_image_frame(all: &str, screen: &str) -> u32 {
    let id = transmitted_id(all);
    let (r, g, b) = rgb(id);
    assert!(
        all.contains(&format!("38;2;{r};{g};{b}")),
        "placeholder cells lack the id color"
    );
    let shown = screen.replace(PLACEHOLDER, "#");
    assert!(shown.contains("#####"), "no placeholder block:\n{shown}");
    assert!(
        shown.contains("after the image"),
        "text after image:\n{shown}"
    );
    assert!(
        !shown.contains("[image: red box]"),
        "fell back to text:\n{shown}"
    );
    id
}

fn rgb(id: u32) -> (u8, u8, u8) {
    match placeholder_color(id) {
        crossterm::style::Color::Rgb { r, g, b } => (r, g, b),
        other => panic!("unexpected color {other:?}"),
    }
}

#[test]
fn explorer_markdown_preview_shows_kitty_placeholder_image() {
    let (dir, _pic) = setup("explorer");
    let mut explorer = Explorer::new(dir.clone(), &dir, &HashMap::new());
    explorer.select_by_name("doc.md");
    explorer.set_preview_mode(true);
    let editor = Editor::new();
    let mut compositor = Compositor::new();
    compositor.open_explorer(explorer);

    let (all, last) = render_until_placeholders(&mut compositor, &editor, &dir);
    let id = assert_image_frame(&all, &last);

    // Sent once: later frames reuse the terminal's copy.
    let next = frame(&mut compositor, &editor, &dir);
    assert!(!next.contains("a=T,U=1"), "image re-transmitted");

    // Exiting frees the terminal's copy.
    let mut out = Vec::new();
    compositor.release_virtual_images(&mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains(&format!("a=d,d=I,i={id}")), "{out:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_markdown_preview_shows_kitty_placeholder_image() {
    let (dir, _pic) = setup("live");
    let mut editor = Editor::new();
    editor.open_file(dir.join("doc.md").to_str().unwrap());
    let buffer_id = editor.active_buffer().id;
    let mut compositor = Compositor::new();
    compositor.set_focused_buffer(buffer_id);
    compositor
        .toggle_markdown_preview(buffer_id, COLS, ROWS)
        .unwrap();

    let (all, last) = render_until_placeholders(&mut compositor, &editor, &dir);
    assert_image_frame(&all, &last);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn image_created_after_the_preview_opened_appears() {
    let (dir, pic) = setup("late");
    std::fs::remove_file(&pic).unwrap();
    let mut explorer = Explorer::new(dir.clone(), &dir, &HashMap::new());
    explorer.select_by_name("doc.md");
    explorer.set_preview_mode(true);
    let editor = Editor::new();
    let mut compositor = Compositor::new();
    compositor.open_explorer(explorer);

    let mut seen_text = false;
    for _ in 0..100 {
        let f = frame(&mut compositor, &editor, &dir);
        seen_text |= f.contains("[image: red box]");
        if seen_text {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(seen_text, "missing image should show as text first");

    // The file appears; the preview re-checks it and shows the picture.
    image::RgbImage::from_pixel(160, 20, image::Rgb([0, 90, 200]))
        .save(&pic)
        .unwrap();
    let mut shown = false;
    for _ in 0..500 {
        if frame(&mut compositor, &editor, &dir).contains(PLACEHOLDER) {
            shown = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(shown, "image created later never replaced the text");

    let _ = std::fs::remove_dir_all(&dir);
}
