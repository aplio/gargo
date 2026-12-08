//! E2E: the explorer sidebar previews Markdown files as rendered text
//! (headings, lists, tables, code blocks) and `m` flips back to the raw
//! source, through the real compositor key-routing and render path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gargo::command::registry::CommandRegistry;
use gargo::config::Config;
use gargo::core::editor::Editor;
use gargo::input::chord::KeyState;
use gargo::syntax::language::LanguageRegistry;
use gargo::syntax::theme::Theme;
use gargo::ui::framework::component::RenderContext;
use gargo::ui::framework::compositor::Compositor;
use gargo::ui::overlays::explorer::Explorer;

mod support;

const COLS: usize = 120;
const ROWS: usize = 30;

fn render_text(
    compositor: &mut Compositor,
    editor: &Editor,
    root: &Path,
    screen: &mut Vec<Vec<char>>,
) -> String {
    let config = Config::default();
    let theme = Theme::dark();
    let key_state = KeyState::Normal;
    let ctx = RenderContext::new(
        COLS, ROWS, editor, &theme, &key_state, &config, root, false, false,
    );
    let mut out = Vec::new();
    compositor
        .render(&ctx, &mut out)
        .expect("render frame to memory");
    support::render_snapshot::apply_ansi_to_screen(screen, &out, COLS, ROWS).join("\n")
}

#[test]
fn explorer_renders_markdown_preview_and_m_shows_raw() {
    let dir: PathBuf = std::env::temp_dir().join("gargo_e2e_explorer_markdown_preview");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("doc.md"),
        "# Guide Title\n\
         \n\
         Some **bold** text.\n\
         \n\
         - first item\n\
         - [x] done task\n\
         \n\
         > quoted line\n\
         \n\
         | Name | Qty |\n\
         |------|----:|\n\
         | pear |   3 |\n\
         \n\
         ```rust\n\
         fn main() {}\n\
         ```\n",
    )
    .unwrap();

    let mut explorer = Explorer::new(dir.clone(), &dir, &HashMap::new());
    explorer.select_by_name("doc.md");
    explorer.set_preview_mode(true);

    let editor = Editor::new();
    let mut compositor = Compositor::new();
    compositor.open_explorer(explorer);
    let mut screen = vec![vec![' '; COLS]; ROWS];

    let mut text = String::new();
    for _ in 0..200 {
        text = render_text(&mut compositor, &editor, &dir, &mut screen);
        if text.contains("Guide Title") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    assert!(text.contains("PREVIEW[md]"), "md title missing:\n{text}");
    for expected in [
        "━━━━━━━━━━━",
        "Some bold text.",
        "• first item",
        "[x] done task",
        "▎ quoted line",
        "┌──────┬─────┐",
        "│ Name │ Qty │",
        "│ pear │   3 │",
        "fn main() {}",
    ] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    assert!(
        !text.contains("# Guide Title"),
        "raw heading shown:\n{text}"
    );
    assert!(!text.contains("**bold**"), "raw emphasis shown:\n{text}");

    // `m` flips the preview to the raw source.
    let registry = CommandRegistry::new();
    let lang_registry = LanguageRegistry::new();
    let config = Config::default();
    compositor.handle_key(
        KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
        &registry,
        &lang_registry,
        &config,
        &KeyState::Normal,
    );
    let text = render_text(&mut compositor, &editor, &dir, &mut screen);
    assert!(!text.contains("PREVIEW[md]"), "still rendered:\n{text}");
    assert!(
        text.contains("# Guide Title"),
        "raw heading missing:\n{text}"
    );
    assert!(
        text.contains("Some **bold** text."),
        "raw text missing:\n{text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
