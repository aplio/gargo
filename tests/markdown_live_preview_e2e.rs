//! E2E: `Toggle Markdown Preview` opens a split showing the active Markdown
//! buffer rendered, re-renders as the buffer is edited, follows the cursor,
//! and closes again — through the real compositor render path.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gargo::config::Config;
use gargo::core::editor::Editor;
use gargo::core::mode::Mode;
use gargo::input::action::{Action, AppAction, WorkspaceAction};
use gargo::input::chord::KeyState;
use gargo::input::keymap::resolve;
use gargo::syntax::theme::Theme;
use gargo::ui::framework::component::RenderContext;
use gargo::ui::framework::compositor::Compositor;

mod support;

const COLS: usize = 100;
const ROWS: usize = 20;

fn render_rows(compositor: &mut Compositor, editor: &Editor, root: &Path) -> Vec<String> {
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
    support::render_snapshot::ansi_bytes_to_rows(&out, COLS, ROWS)
}

/// The right half of the screen (the preview pane after a vertical split).
fn right_half(rows: &[String]) -> String {
    rows.iter()
        .map(|r| r.chars().skip(COLS / 2).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup(name: &str, content: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("gargo_e2e_md_live_{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("notes.md");
    std::fs::write(&file, content).unwrap();
    (dir, file)
}

#[test]
fn spc_m_resolves_to_toggle_markdown_preview() {
    let mut state = KeyState::Normal;
    let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
    let m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);
    resolve(space, &mut state, &Mode::Normal, false);
    assert_eq!(
        resolve(m, &mut state, &Mode::Normal, false),
        Action::App(AppAction::Workspace(WorkspaceAction::ToggleMarkdownPreview))
    );
}

#[test]
fn markdown_preview_split_renders_live_and_toggles_off() {
    let (dir, file) = setup("toggle", "# Live Title\n\n- alpha\n- beta\n");
    let mut editor = Editor::new();
    editor.open_file(file.to_str().unwrap());
    let buffer_id = editor.active_buffer().id;
    let mut compositor = Compositor::new();
    compositor.set_focused_buffer(buffer_id);

    let opened = compositor
        .toggle_markdown_preview(buffer_id, COLS, ROWS)
        .expect("open preview");
    assert!(opened);
    assert_eq!(compositor.window_count(), 2);
    assert!(
        !compositor.focused_window_is_markdown_preview(),
        "focus stays on the source window"
    );

    let rows = render_rows(&mut compositor, &editor, &dir);
    let left: String = rows
        .iter()
        .map(|r| r.chars().take(COLS / 2).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let right = right_half(&rows);
    assert!(left.contains("# Live Title"), "source pane raw:\n{left}");
    assert!(right.contains("PREVIEW[md]: notes.md"), "title:\n{right}");
    assert!(right.contains("Live Title"), "heading:\n{right}");
    assert!(right.contains("━━━━━━━━━━"), "heading rule:\n{right}");
    assert!(right.contains("• alpha"), "bullet:\n{right}");
    assert!(!right.contains("- alpha"), "raw list leaked:\n{right}");

    // Editing the buffer re-renders the preview on the next frame.
    let doc = editor.active_buffer_mut();
    let end = doc.rope.len_chars();
    doc.insert_text_at(end, "- gamma **bold**\n");
    let right = right_half(&render_rows(&mut compositor, &editor, &dir));
    assert!(right.contains("• gamma bold"), "live edit:\n{right}");

    // Toggling again closes the preview.
    let opened = compositor
        .toggle_markdown_preview(buffer_id, COLS, ROWS)
        .expect("close preview");
    assert!(!opened);
    assert_eq!(compositor.window_count(), 1);
    let rows = render_rows(&mut compositor, &editor, &dir).join("\n");
    assert!(!rows.contains("PREVIEW[md]"), "preview gone:\n{rows}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn markdown_preview_follows_cursor() {
    let mut content = String::from("# Top\n\n");
    for i in 0..40 {
        content.push_str(&format!("para {i}\n\n"));
    }
    content.push_str("## Bottom Heading\n");
    let (dir, file) = setup("follow", &content);
    let mut editor = Editor::new();
    editor.open_file(file.to_str().unwrap());
    let buffer_id = editor.active_buffer().id;
    let mut compositor = Compositor::new();
    compositor.set_focused_buffer(buffer_id);
    compositor
        .toggle_markdown_preview(buffer_id, COLS, ROWS)
        .unwrap();

    let right = right_half(&render_rows(&mut compositor, &editor, &dir));
    assert!(right.contains("Top"), "starts at top:\n{right}");
    assert!(!right.contains("Bottom Heading"), "{right}");

    // Jump the cursor to the last line, scrolled like the editor would.
    let doc = editor.active_buffer_mut();
    let last_line = doc.rope.len_lines().saturating_sub(2);
    let pos = doc.rope.line_to_char(last_line);
    doc.cursors = vec![pos];
    doc.scroll_offset = last_line.saturating_sub(10);
    let right = right_half(&render_rows(&mut compositor, &editor, &dir));
    assert!(right.contains("Bottom Heading"), "follows cursor:\n{right}");
    assert!(!right.contains("para 0\n"), "{right}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn toggle_action_via_app_reports_state_and_rejects_non_markdown() {
    use gargo::app::App;
    let (dir, file) = setup("app", "# Hi\n");
    let rs = dir.join("main.rs");
    std::fs::write(&rs, "fn main() {}\n").unwrap();
    let config = || {
        let mut c = Config::default();
        c.plugins.enabled.clear();
        c
    };
    let toggle = || Action::App(AppAction::Workspace(WorkspaceAction::ToggleMarkdownPreview));

    let mut editor = Editor::new();
    editor.open_file(file.to_str().unwrap());
    let md_id = editor.active_buffer().id;
    let mut app = App::new(editor, config(), Some(dir.as_path()));
    app.dispatch_action(toggle());
    assert_eq!(
        app.editor().message.as_deref(),
        Some("Markdown preview: on")
    );
    assert_eq!(
        app.editor().active_buffer().id,
        md_id,
        "source stays active"
    );
    app.dispatch_action(toggle());
    assert_eq!(
        app.editor().message.as_deref(),
        Some("Markdown preview: off")
    );

    let mut editor = Editor::new();
    editor.open_file(rs.to_str().unwrap());
    let mut app = App::new(editor, config(), Some(dir.as_path()));
    app.dispatch_action(toggle());
    assert_eq!(
        app.editor().message.as_deref(),
        Some("Markdown preview: not a Markdown file")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn markdown_preview_stays_still_while_cursor_moves_in_view() {
    // Mixed blocks whose rendered height differs from their source height
    // (headings gain rules, lists lose blank lines), which used to make the
    // preview shift on every cursor move.
    let mut content = String::new();
    for k in 0..15 {
        content.push_str(&format!(
            "## Section {k}\n- item a{k}\n- item b{k}\n\nPara {k} {}\n\n",
            "word ".repeat(12)
        ));
    }
    let (dir, file) = setup("still", &content);
    let mut editor = Editor::new();
    editor.open_file(file.to_str().unwrap());
    let buffer_id = editor.active_buffer().id;
    let mut compositor = Compositor::new();
    compositor.set_focused_buffer(buffer_id);
    compositor
        .toggle_markdown_preview(buffer_id, COLS, ROWS)
        .unwrap();

    // Frames are diffs, so replay them onto one screen like a terminal.
    let mut screen = vec![vec![' '; COLS]; ROWS];
    let mut frame = |line: usize, top: usize| {
        let doc = editor.active_buffer_mut();
        doc.cursors = vec![doc.rope.line_to_char(line)];
        doc.scroll_offset = top;
        let config = Config::default();
        let theme = Theme::dark();
        let key_state = KeyState::Normal;
        let ctx = RenderContext::new(
            COLS, ROWS, &editor, &theme, &key_state, &config, &dir, false, false,
        );
        let mut out = Vec::new();
        compositor.render(&ctx, &mut out).unwrap();
        let rows = support::render_snapshot::apply_ansi_to_screen(&mut screen, &out, COLS, ROWS);
        // Leave out the status bar, which shows the cursor position.
        right_half(&rows[..ROWS - 2])
    };
    let first = frame(0, 0);
    for line in 1..8 {
        assert_eq!(frame(line, 0), first, "preview moved at cursor line {line}");
    }
    // Scrolling the source scrolls the preview.
    let scrolled = frame(20, 12);
    assert_ne!(scrolled, first, "preview ignored the source scroll");
    assert!(scrolled.contains("Section 3"), "{scrolled}");

    let _ = std::fs::remove_dir_all(&dir);
}
