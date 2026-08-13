use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use std::rc::Rc;

use crossterm::{
    event::{Event, KeyCode, KeyModifiers, MouseEventKind},
    terminal,
};
use event_loop::{FRAME_DURATION_60_FPS, poll_event_until};

use crate::command::appearance_runtime::{Appearance, AppearanceRuntimeHandle};
use crate::command::commit_log_runtime::{CommitLogEvent, CommitLogRuntimeHandle};
use crate::command::file_index_runtime::{
    FileIndexRuntimeCommand, FileIndexRuntimeEvent, FileIndexRuntimeHandle,
};
use crate::command::git::GitFileStatus;
use crate::command::git_index_runtime::{
    GitIndexRuntimeCommand, GitIndexRuntimeEvent, GitIndexRuntimeHandle, GitIndexSnapshot,
    collect_git_index_snapshot,
};
use crate::command::git_runtime::{
    GitRuntimeCommand, GitRuntimeDebounceConfig, GitRuntimeEvent, GitRuntimeHandle,
};
use crate::command::git_view_diff_runtime::GitViewDiffRuntimeHandle;
use crate::command::history::CommandHistory;
use crate::command::in_editor_diff::{DiffJumpTarget, InEditorDiffView, build_in_editor_diff_view};
use crate::command::recent_projects::RecentProjectsStore;
use crate::command::registry::{CommandContext, CommandEffect, CommandRegistry, copy_to_clipboard};
use crate::command::update_check_runtime::{UpdateCheckRuntimeEvent, UpdateCheckRuntimeHandle};
use crate::config::{Config, FileIndexMode, app_data_dir};
use crate::core::document::{Document, Selection};
use crate::core::editor::{Editor, JumpLocation};
use crate::core::lsp_types::{LspCompletionContext, LspCompletionItem, LspRange};
use crate::core::markdown_link::link_edit_context_at_cursor;
use crate::core::mode;
use crate::input::action::{
    Action, AppAction, BufferAction, CoreAction, IntegrationAction, LifecycleAction,
    NavigationAction, ProjectAction, UiAction, WindowAction, WindowSplitAxis, WorkspaceAction,
};
use crate::input::chord::KeyState;
use crate::log::debug_log;
use crate::plugin::host::PluginHost;
use crate::plugin::registry::build_plugin_host;
use crate::plugin::types::{
    LspDiagnosticPickerEntry, LspPickerLocation, LspSymbolPickerEntry, PluginContext, PluginEvent,
    PluginOutput,
};
use crate::project::FileFilter;
use crate::syntax::symbol::{extract_definition_sections, extract_symbols};
use crate::syntax::theme::Theme;
use crate::ui::framework::component::{EventResult, RenderContext};
use crate::ui::framework::compositor::Compositor;
use crate::ui::overlays::explorer::popup::ExplorerPopup;
use crate::ui::overlays::explorer::sidebar::Explorer;
use crate::ui::overlays::git::view::{GitView, GitViewIndexSnapshot, RepoSection};
use crate::ui::overlays::palette::Palette;
use crate::ui::overlays::palette::{
    GitBranchPickerEntry, GlobalSearchBufferSource, JumpPickerEntry, ReferencePickerEntry,
    SmartCopyPickerEntry,
};
use crate::ui::overlays::project::root_picker::ProjectRootPopup;
use crate::ui::overlays::project::save_as_popup::SaveAsPopup;
use crate::ui::shared::filtering::fuzzy_match;
use crate::ui::views::text_view::reserved_left_gutter_width;
use crate::upgrade::UpgradeCheckStatus;
use serde::{Deserialize, Serialize};

#[path = "app/click.rs"]
mod click;
#[path = "app/dispatch_app.rs"]
mod dispatch_app;
#[path = "app/dispatch_core.rs"]
mod dispatch_core;
#[path = "app/event_loop.rs"]
mod event_loop;
#[path = "app/expand.rs"]
mod expand;
#[path = "app/open_click.rs"]
mod open_click;
#[path = "app/symbol_nav.rs"]
mod symbol_nav;

const DIRTY_CLOSE_WARNING: &str = "buffer is dirty. ctrl c to force close.";
const CLOSE_ABORTED_MESSAGE: &str = "Close aborted";
const UPDATE_CHECK_CACHE_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpandedLspSnippet {
    text: String,
    cursor_char_offset: usize,
    tabstops: Vec<LspSnippetTabstop>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LspSnippetTabstop {
    index: u32,
    ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LspSnippetSession {
    document_id: usize,
    document_path: Option<PathBuf>,
    expected_version: u64,
    tabstops: Vec<LspSnippetTabstop>,
    active: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LspSnippetEditPlan {
    start: usize,
    end: usize,
    inserted: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLspSave {
    document_id: usize,
    path: PathBuf,
    context: crate::core::lsp_types::LspRequestContext,
}

#[derive(Debug)]
struct PreparedLspCompletionEdit {
    start: usize,
    end: usize,
    new_text: String,
    primary: bool,
}

#[derive(Debug)]
struct PreparedLspDocumentEdits {
    path: PathBuf,
    document_id: Option<usize>,
    edits: Vec<PreparedLspTextEdit>,
}

#[derive(Debug)]
struct PreparedLspTextEdit {
    start: usize,
    end: usize,
    new_text: String,
}

struct ClosedBufferInfo {
    doc_id: usize,
    path: Option<PathBuf>,
}

struct InEditorDiffBufferState {
    line_targets: HashMap<usize, DiffJumpTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResultsJumpTarget {
    path: PathBuf,
    line: usize,
    char_col: usize,
}

struct SearchResultsBufferState {
    line_targets: HashMap<usize, SearchResultsJumpTarget>,
}

struct GitCommitBufferState {
    project_root: PathBuf,
    commit_editmsg_path: PathBuf,
}

/// Result of finalizing a git commit message buffer on close: the status-bar
/// message to show, plus whether a commit actually landed (so the caller can
/// refresh git state only on success).
struct GitCommitOutcome {
    message: String,
    committed: bool,
}

impl GitCommitOutcome {
    fn committed(message: String) -> Self {
        Self {
            message,
            committed: true,
        }
    }

    fn aborted(message: String) -> Self {
        Self {
            message,
            committed: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CountBehavior {
    Repeat,
    LineSelect,
    AbsoluteLineJump,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastUsedSidebar {
    ExplorerRegular,
    ExplorerChangedFiles,
    GitView,
    CommitLog,
    BranchCompare,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UpdateCheckCache {
    checked_at_unix_secs: u64,
    current_version: String,
    latest_version: String,
    has_update: bool,
}

impl UpdateCheckCache {
    fn from_status(status: &UpgradeCheckStatus, checked_at_unix_secs: u64) -> Self {
        Self {
            checked_at_unix_secs,
            current_version: status.current_version().to_string(),
            latest_version: status.latest_version().to_string(),
            has_update: status.has_update(),
        }
    }
}

pub struct App {
    editor: Editor,
    compositor: Compositor,
    registry: CommandRegistry,
    config: Config,
    theme: Theme,
    /// Polls the OS light/dark setting while `[theme] follow_os_appearance`
    /// is on. `None` when following is off or the worker could not start.
    appearance_runtime: Option<AppearanceRuntimeHandle>,
    /// A theme is on screen for preview only (the theme picker is open).
    /// Restoring means rebuilding from `config`, never from a remembered
    /// value: the config is what the editor is supposed to look like, and a
    /// remembered copy goes stale the moment anything else changes it.
    theme_preview_active: bool,
    project_root: PathBuf,
    file_list: Vec<String>,
    file_index_loading: bool,
    file_index_requested_for_root: bool,
    key_state: KeyState,
    last_explorer_dir: Option<PathBuf>,
    last_explorer_selected: Option<String>,
    last_used_sidebar: Option<LastUsedSidebar>,
    /// The most-recently-closed sidebar Explorer (regular / changed-files /
    /// branch-compare), kept whole so Ctrl+0 can restore it with its
    /// selection and scroll position intact.
    stashed_explorer: Option<Explorer>,
    close_confirm: bool,
    git_status_cache: HashMap<String, GitFileStatus>,
    discovered_repos: Vec<PathBuf>,
    git_index_snapshot: GitIndexSnapshot,
    git_index_snapshot_root: Option<PathBuf>,
    git_multi_index_snapshots: Vec<(PathBuf, GitIndexSnapshot)>,
    git_index_loading: bool,
    git_index_loading_root: Option<PathBuf>,
    git_index_requested_for_root: bool,
    git_runtime: Option<GitRuntimeHandle>,
    git_index_runtime: Option<GitIndexRuntimeHandle>,
    git_view_diff_runtime: Option<GitViewDiffRuntimeHandle>,
    commit_log_runtime: Option<CommitLogRuntimeHandle>,
    file_index_runtime: Option<FileIndexRuntimeHandle>,
    update_check_runtime: Option<UpdateCheckRuntimeHandle>,
    command_history: Rc<CommandHistory>,
    recent_projects: RecentProjectsStore,
    /// Lazily-opened store of branch-compare "viewed" checkboxes, shared with
    /// the web compare page (`~/.local/share/gargo/diff_viewed.db`).
    diff_viewed_store: Option<crate::command::diff_viewed::ViewedStore>,
    plugin_host: PluginHost,
    /// Lazily-built tree-sitter symbol index for fuzzy goto-definition; `None`
    /// until the first lookup so users who never trigger it pay no scan cost.
    symbol_index: Option<std::sync::Arc<crate::command::symbol_index::SymbolIndex>>,
    pending_count: Option<usize>,
    pending_edit_jump_locations: Vec<JumpLocation>,
    suspend_jump_recording: bool,
    in_editor_diff_buffers: HashMap<usize, InEditorDiffBufferState>,
    search_results_buffers: HashMap<usize, SearchResultsBufferState>,
    git_commit_buffers: HashMap<usize, GitCommitBufferState>,
    home_screen_active: bool,
    home_screen_update_notice: Option<String>,
    home_screen_update_check_requested: bool,
    last_term_cols: usize,
    last_term_rows: usize,
    /// Text columns of the focused pane (pane width minus gutter) as of the
    /// last frame. Display-line motions (`gj`/`gk`) need it to know where the
    /// wrapped rows break.
    last_text_width: usize,
    expand_chain: Option<expand::ExpandChain>,
    /// Active completion snippet placeholders in absolute character offsets.
    /// The session is intentionally app-local: LSP response routing remains
    /// independent from subsequent editor mutations.
    lsp_snippet_session: Option<LspSnippetSession>,
    /// A user save intercepted while document formatting is in flight.
    /// Only one can exist because switching buffers invalidates the request.
    pending_lsp_save: Option<PendingLspSave>,
    next_lsp_save_request_token: u64,
    /// Anchor char position for an in-progress mouse drag selection. Set when
    /// the left button goes down inside a buffer pane; consumed by
    /// `Action::BufferDrag` events until the button is released.
    drag_anchor: Option<(usize, usize)>,
    /// Edge auto-scroll for an in-flight drag selection: while the pointer
    /// rests on (or past) a pane's top/bottom row, the frame loop replays the
    /// last drag position so the view keeps scrolling without mouse motion.
    drag_autoscroll: Option<click::DragAutoscroll>,
    /// Background `git push` plumbing (lazygit-style, non-blocking): the worker
    /// thread sends its final status-bar message over `git_push_tx`, drained in
    /// `poll_git_push`. `git_push_in_flight` guards against overlapping pushes.
    git_push_tx: mpsc::Sender<String>,
    git_push_rx: mpsc::Receiver<String>,
    git_push_in_flight: bool,
}

impl App {
    pub fn new(editor: Editor, config: Config, start_path: Option<&Path>) -> Self {
        crate::ui::popup_layout::set_popup_percent(
            config.ui.popup_width_percent,
            config.ui.popup_height_percent,
        );
        let project_root = crate::project::find_project_root(start_path);
        let file_index_runtime = Self::build_file_index_runtime().ok();
        let git_index_runtime = Self::build_git_index_runtime().ok();
        let (file_list, file_index_loading, file_index_requested_for_root) =
            match config.performance.file_index.mode {
                FileIndexMode::Eager => (
                    crate::project::collect_files_with_filter(
                        &project_root,
                        FileFilter::from_config(&config),
                    ),
                    false,
                    true,
                ),
                FileIndexMode::Lazy => (Vec::new(), false, false),
            };
        let home_screen_active = should_show_home_screen(start_path, &editor);
        let fresh_update_cache =
            load_fresh_update_check_cache(&app_data_dir(), unix_timestamp_secs());
        let home_screen_update_notice = fresh_update_cache
            .as_ref()
            .and_then(home_screen_notice_from_cache);

        debug_log!(
            &config,
            "startup: debug={}, log_path={:?}",
            config.debug,
            config.debug_log_path
        );

        let git_status_cache = HashMap::new();
        let discovered_repos = crate::project::discover_sub_repos(&project_root);
        let git_runtime = Self::build_git_runtime(&config).ok();
        let git_view_diff_runtime = Self::build_git_view_diff_runtime().ok();
        let commit_log_runtime = Self::build_commit_log_runtime().ok();

        let command_history = Rc::new(CommandHistory::new(&project_root));
        let recent_projects = RecentProjectsStore::new();
        let (git_push_tx, git_push_rx) = mpsc::channel();

        let mut app = Self {
            editor,
            compositor: Compositor::new(),
            registry: CommandRegistry::new(),
            theme: Theme::from_config(&config.theme),
            appearance_runtime: None,
            theme_preview_active: false,
            config,
            project_root,
            file_list,
            file_index_loading,
            file_index_requested_for_root,
            key_state: KeyState::Normal,
            last_explorer_dir: None,
            last_explorer_selected: None,
            last_used_sidebar: None,
            stashed_explorer: None,
            close_confirm: false,
            git_status_cache,
            discovered_repos,
            git_index_snapshot: GitIndexSnapshot::default(),
            git_multi_index_snapshots: Vec::new(),
            git_index_snapshot_root: None,
            git_index_loading: false,
            git_index_loading_root: None,
            git_index_requested_for_root: false,
            git_runtime,
            git_index_runtime,
            git_view_diff_runtime,
            commit_log_runtime,
            file_index_runtime,
            update_check_runtime: None,
            command_history,
            recent_projects,
            diff_viewed_store: None,
            plugin_host: PluginHost::new(Vec::new()),
            symbol_index: None,
            pending_count: None,
            pending_edit_jump_locations: Vec::new(),
            suspend_jump_recording: false,
            in_editor_diff_buffers: HashMap::new(),
            search_results_buffers: HashMap::new(),
            git_commit_buffers: HashMap::new(),
            home_screen_active,
            home_screen_update_notice,
            home_screen_update_check_requested: !home_screen_active || fresh_update_cache.is_some(),
            last_term_cols: 120,
            last_term_rows: 40,
            last_text_width: 0,
            expand_chain: None,
            lsp_snippet_session: None,
            pending_lsp_save: None,
            next_lsp_save_request_token: 1,
            drag_anchor: None,
            drag_autoscroll: None,
            git_push_tx,
            git_push_rx,
            git_push_in_flight: false,
        };
        app.start_lazy_file_index_prefetch_if_possible();
        app.start_git_index_prefetch_if_possible();
        app.sync_appearance_runtime();
        app.rebuild_registry_and_plugin_host();
        app.emit_plugin_event(PluginEvent::BufferActivated {
            doc_id: app.editor.active_buffer().id,
        });
        app.queue_git_status_refresh(true);
        app.queue_active_doc_git_refresh(true);
        app
    }

    /// Move the active buffer's cursor to `line` (0-based); startup jump for
    /// the CLI's vi-style `+N` argument.
    pub fn jump_active_buffer_to_line(&mut self, line: usize) {
        self.editor
            .active_buffer_mut()
            .set_cursor_line_char(line, 0);
    }

    fn count_behavior(action: &CoreAction) -> Option<CountBehavior> {
        match action {
            CoreAction::MoveRight
            | CoreAction::MoveLeft
            | CoreAction::MoveDown
            | CoreAction::MoveUp
            | CoreAction::MoveDownDisplay
            | CoreAction::MoveUpDisplay
            | CoreAction::MoveWordForward
            | CoreAction::MoveWordForwardEnd
            | CoreAction::MoveWordBackward
            | CoreAction::MoveLongWordForward
            | CoreAction::MoveLongWordForwardEnd
            | CoreAction::MoveLongWordBackward
            | CoreAction::ExtendLineSelection
            | CoreAction::SearchNext
            | CoreAction::SearchPrev => Some(CountBehavior::Repeat),
            CoreAction::SelectLine => Some(CountBehavior::LineSelect),
            CoreAction::MoveToFileEnd => Some(CountBehavior::AbsoluteLineJump),
            _ => None,
        }
    }

    fn build_git_runtime(config: &Config) -> Result<GitRuntimeHandle, String> {
        GitRuntimeHandle::new(GitRuntimeDebounceConfig {
            gutter_high_priority_ms: config.git.gutter_debounce_high_priority_ms,
            gutter_normal_ms: config.git.gutter_debounce_normal_ms,
        })
    }

    fn build_git_view_diff_runtime() -> Result<GitViewDiffRuntimeHandle, String> {
        GitViewDiffRuntimeHandle::new()
    }

    fn build_commit_log_runtime() -> Result<CommitLogRuntimeHandle, String> {
        CommitLogRuntimeHandle::new()
    }

    fn build_git_index_runtime() -> Result<GitIndexRuntimeHandle, String> {
        GitIndexRuntimeHandle::new()
    }

    fn build_file_index_runtime() -> Result<FileIndexRuntimeHandle, String> {
        FileIndexRuntimeHandle::new()
    }

    fn build_update_check_runtime() -> Result<UpdateCheckRuntimeHandle, String> {
        UpdateCheckRuntimeHandle::new()
    }

    #[cfg(test)]
    fn is_home_screen_active(&self) -> bool {
        self.home_screen_active
    }

    fn materialize_scratch_from_home_if_needed(&mut self) {
        if self.home_screen_active {
            self.home_screen_active = false;
        }
    }

    /// True when the active buffer has no associated file path (scratch) or
    /// has no content. Used by the sidebar explorer to choose whether to
    /// auto-enable preview mode on open.
    pub(crate) fn active_buffer_is_blank(&self) -> bool {
        let buf = self.editor.active_buffer();
        buf.file_path.is_none() || buf.rope.len_chars() == 0
    }

    /// Returns the git repo root for the active buffer, falling back to
    /// `self.project_root` when the buffer has no file path or isn't in a repo.
    fn active_buffer_repo_root(&self) -> PathBuf {
        self.editor
            .active_buffer()
            .file_path
            .as_ref()
            .and_then(|p| crate::command::git::repo_root_for_path(p).ok())
            .unwrap_or_else(|| self.project_root.clone())
    }

    fn active_buffer_should_refresh_project_scoped_state(&self) -> bool {
        let Some(path) = self.editor.active_buffer().file_path.as_deref() else {
            return true;
        };
        path_is_within_project_root(&self.project_root, path)
    }

    fn is_multi_repo(&self) -> bool {
        self.discovered_repos.len() > 1
    }

    fn queue_git_status_refresh(&self, high_priority: bool) {
        let Some(runtime) = &self.git_runtime else {
            return;
        };
        if self.is_multi_repo() {
            let _ = runtime
                .command_tx
                .send(GitRuntimeCommand::RefreshMultiStatus {
                    repos: self.discovered_repos.clone(),
                    high_priority,
                });
        } else {
            let _ = runtime.command_tx.send(GitRuntimeCommand::RefreshStatus {
                project_root: self.active_buffer_repo_root(),
                high_priority,
            });
        }
    }

    fn queue_active_doc_git_refresh(&self, high_priority: bool) {
        let Some(runtime) = &self.git_runtime else {
            return;
        };
        let doc = self.editor.active_buffer();
        let Some(path) = doc.file_path.clone() else {
            let _ = runtime
                .command_tx
                .send(GitRuntimeCommand::ClearDocument { doc_id: doc.id });
            return;
        };
        let _ = runtime.command_tx.send(GitRuntimeCommand::UpdateDocument {
            doc_id: doc.id,
            path,
            content: doc.rope.to_string(),
            high_priority,
        });
    }

    fn git_view_index_snapshot(&self) -> GitViewIndexSnapshot {
        GitViewIndexSnapshot {
            branch: self.git_index_snapshot.branch.clone(),
            changed: self.git_index_snapshot.changed.clone(),
            staged: self.git_index_snapshot.staged.clone(),
        }
    }

    fn git_index_matches_root(&self, repo_root: &Path) -> bool {
        self.git_index_snapshot_root.as_deref() == Some(repo_root)
    }

    fn git_index_loading_for_root(&self, repo_root: &Path) -> bool {
        self.git_index_loading_root.as_deref() == Some(repo_root)
    }

    fn git_view_index_snapshot_for_root(&self, repo_root: &Path) -> Option<GitViewIndexSnapshot> {
        self.git_index_matches_root(repo_root)
            .then(|| self.git_view_index_snapshot())
    }

    fn branch_picker_entries_from(
        branches: &[crate::command::git_index_runtime::GitIndexBranchEntry],
    ) -> Vec<GitBranchPickerEntry> {
        branches
            .iter()
            .map(|entry| GitBranchPickerEntry {
                branch_name: entry.name.clone(),
                label: if entry.is_current {
                    format!("* {}", entry.name)
                } else {
                    format!("  {}", entry.name)
                },
                preview_lines: entry.preview_lines.clone(),
            })
            .collect()
    }

    fn git_branch_picker_entries(&self) -> Vec<GitBranchPickerEntry> {
        Self::branch_picker_entries_from(&self.git_index_snapshot.branches)
    }

    fn git_branch_picker_entries_for_root(&self, repo_root: &Path) -> Vec<GitBranchPickerEntry> {
        if self.git_index_matches_root(repo_root) && !self.git_index_snapshot.branches.is_empty() {
            return self.git_branch_picker_entries();
        }
        // The live index hasn't produced branches for this repo yet (e.g.
        // right after startup): serve the list persisted by the last full
        // index pass. Possibly stale, but the refresh replaces it in the
        // open palette as soon as it lands.
        Self::branch_picker_entries_from(&self.recent_projects.load_branch_cache(repo_root))
    }

    /// Move previously used compare bases to the front (most recent first),
    /// so an empty-input compare picker offers them immediately.
    fn reorder_by_recent_compare_bases(
        &self,
        repo_root: &Path,
        mut entries: Vec<GitBranchPickerEntry>,
    ) -> Vec<GitBranchPickerEntry> {
        let recents = self.recent_projects.get_recent_compare_bases(repo_root);
        if recents.is_empty() {
            return entries;
        }
        let mut ordered = Vec::with_capacity(entries.len());
        for name in &recents {
            if let Some(pos) = entries.iter().position(|entry| &entry.branch_name == name) {
                ordered.push(entries.remove(pos));
            }
        }
        ordered.extend(entries);
        ordered
    }

    fn queue_git_index_refresh(&mut self) {
        self.git_index_requested_for_root = true;

        if self.is_multi_repo() {
            let Some(runtime) = &self.git_index_runtime else {
                // Synchronous fallback for multi-repo
                self.git_multi_index_snapshots = self
                    .discovered_repos
                    .iter()
                    .map(|r| (r.clone(), collect_git_index_snapshot(r)))
                    .collect();
                self.git_index_loading = false;
                self.git_index_loading_root = None;
                self.refresh_git_index_consumers();
                return;
            };
            self.git_index_loading = true;
            self.git_index_loading_root = Some(self.project_root.clone());
            if runtime
                .command_tx
                .send(GitIndexRuntimeCommand::RefreshMulti {
                    repos: self.discovered_repos.clone(),
                })
                .is_err()
            {
                self.git_index_loading = false;
                self.git_index_loading_root = None;
                self.git_index_requested_for_root = false;
            }
            return;
        }

        let repo_root = self.active_buffer_repo_root();
        let Some(runtime) = &self.git_index_runtime else {
            self.git_index_snapshot = collect_git_index_snapshot(&repo_root);
            self.git_index_snapshot_root = Some(repo_root);
            self.git_index_loading = false;
            self.git_index_loading_root = None;
            self.refresh_git_index_consumers();
            return;
        };
        self.git_index_loading = true;
        self.git_index_loading_root = Some(repo_root.clone());
        if runtime
            .command_tx
            .send(GitIndexRuntimeCommand::Refresh {
                project_root: repo_root,
            })
            .is_err()
        {
            self.git_index_loading = false;
            self.git_index_loading_root = None;
            self.git_index_requested_for_root = false;
        }
    }

    fn start_git_index_prefetch_if_possible(&mut self) {
        if self.git_index_loading || self.git_index_requested_for_root {
            return;
        }

        let Some(command_tx) = self
            .git_index_runtime
            .as_ref()
            .map(|runtime| runtime.command_tx.clone())
        else {
            return;
        };

        self.git_index_requested_for_root = true;
        self.git_index_loading = true;
        self.git_index_loading_root = Some(self.project_root.clone());

        let cmd = if self.is_multi_repo() {
            GitIndexRuntimeCommand::RefreshMulti {
                repos: self.discovered_repos.clone(),
            }
        } else {
            GitIndexRuntimeCommand::Refresh {
                project_root: self.project_root.clone(),
            }
        };
        if command_tx.send(cmd).is_err() {
            self.git_index_loading = false;
            self.git_index_loading_root = None;
            self.git_index_requested_for_root = false;
        }
    }

    fn ensure_git_index_started_if_needed(&mut self) {
        if self.is_multi_repo() {
            // For multi-repo, check if we already have snapshots or are loading
            if !self.git_multi_index_snapshots.is_empty() || self.git_index_loading {
                return;
            }
            self.queue_git_index_refresh();
            return;
        }
        let repo_root = self.active_buffer_repo_root();
        if self.git_index_matches_root(&repo_root) || self.git_index_loading_for_root(&repo_root) {
            return;
        }
        self.queue_git_index_refresh();
    }

    fn queue_git_index_refresh_if_idle(&mut self) {
        if self.git_index_runtime.is_none() {
            return;
        }
        let repo_root = self.active_buffer_repo_root();
        if self.git_index_loading_for_root(&repo_root) {
            return;
        }
        self.queue_git_index_refresh();
    }

    fn refresh_git_index_consumers(&mut self) {
        // Prepare data before borrowing compositor mutably
        let snapshot = self.git_view_index_snapshot();
        let snapshot_root = self.git_index_snapshot_root.clone();
        let multi_snapshots: Vec<(PathBuf, GitViewIndexSnapshot)> = self
            .git_multi_index_snapshots
            .iter()
            .map(|(root, snap)| {
                (
                    root.clone(),
                    GitViewIndexSnapshot {
                        branch: snap.branch.clone(),
                        changed: snap.changed.clone(),
                        staged: snap.staged.clone(),
                    },
                )
            })
            .collect();

        if let Some(git_view) = self.compositor.git_view_mut() {
            if git_view.is_multi_repo() && !multi_snapshots.is_empty() {
                git_view.apply_multi_index_snapshots(multi_snapshots);
            } else if snapshot_root.as_deref() == Some(git_view.project_root()) {
                git_view.apply_index_snapshot(snapshot);
            }
        }
        let active_repo_root = self.active_buffer_repo_root();
        let mut branch_entries = self.git_branch_picker_entries_for_root(&active_repo_root);
        let is_compare_picker = self
            .compositor
            .palette_mut()
            .is_some_and(|palette| palette.is_git_branch_compare_picker());
        if is_compare_picker {
            branch_entries =
                self.reorder_by_recent_compare_bases(&active_repo_root, branch_entries);
        }
        if let Some(palette) = self.compositor.palette_mut() {
            palette.set_git_branch_entries(branch_entries);
        }
    }

    fn poll_git_index_runtime(&mut self) {
        let mut drained_events = Vec::new();
        if let Some(runtime) = &self.git_index_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                drained_events.push(event);
            }
        }

        let mut updated = false;
        for event in drained_events {
            match event {
                GitIndexRuntimeEvent::Ready {
                    project_root,
                    mut snapshot,
                } => {
                    // A refresh sends a quick status-only snapshot first
                    // (branches empty, `branches_ready: false`) and the full
                    // branch list later. Keep the previously indexed branches
                    // in the meantime so pickers open instantly with cached
                    // data instead of "Indexing git branches...". The loading
                    // flags below still track the incoming phase, so the full
                    // snapshot is awaited as before.
                    let branches_ready = snapshot.branches_ready;
                    if !snapshot.branches_ready
                        && self.git_index_snapshot.branches_ready
                        && self.git_index_snapshot_root.as_deref() == Some(project_root.as_path())
                    {
                        snapshot.branches = std::mem::take(&mut self.git_index_snapshot.branches);
                        snapshot.branches_ready = true;
                    }
                    // Persist each fully indexed branch list so the next
                    // session's pickers open instantly from disk.
                    if branches_ready && !snapshot.branches.is_empty() {
                        let _ = self
                            .recent_projects
                            .save_branch_cache(&project_root, &snapshot.branches);
                    }
                    self.git_index_snapshot = snapshot;
                    self.git_index_snapshot_root = Some(project_root.clone());
                    if branches_ready {
                        if self.git_index_loading_root.as_deref() == Some(project_root.as_path()) {
                            self.git_index_loading_root = None;
                        }
                    } else if self.git_index_loading_root.is_none() {
                        self.git_index_loading_root = Some(project_root.clone());
                    }
                    self.git_index_loading = self.git_index_loading_root.is_some();
                    self.git_index_requested_for_root = true;
                    updated = true;
                }
                GitIndexRuntimeEvent::MultiReady { snapshots } => {
                    self.git_multi_index_snapshots = snapshots;
                    self.git_index_loading = false;
                    self.git_index_loading_root = None;
                    self.git_index_requested_for_root = true;
                    updated = true;
                }
                GitIndexRuntimeEvent::BranchDiffReady {
                    project_root,
                    base_branch,
                    files,
                    content_hashes,
                } => {
                    let matches = self
                        .compositor
                        .explorer_mut()
                        .map(|explorer| {
                            explorer.is_branch_compare()
                                && explorer.branch_compare_base() == Some(base_branch.as_str())
                                && explorer.current_dir() == project_root.as_path()
                        })
                        .unwrap_or(false);
                    if matches {
                        let viewed = crate::command::git::branch_compare_viewed_paths(
                            self.diff_viewed_store(),
                            &project_root,
                            &base_branch,
                            &content_hashes,
                        );
                        if let Some(explorer) = self.compositor.explorer_mut() {
                            explorer.apply_branch_diff_files(files);
                            explorer.set_branch_compare_viewed(viewed);
                        }
                    }
                }
            }
        }

        if updated {
            self.refresh_git_index_consumers();
        }
    }

    fn queue_branch_diff_refresh(&self, repo_root: PathBuf, base_branch: String) {
        let Some(runtime) = &self.git_index_runtime else {
            return;
        };
        let _ = runtime
            .command_tx
            .send(GitIndexRuntimeCommand::RefreshBranchDiff {
                project_root: repo_root,
                base_branch,
            });
    }

    /// If the branch-compare sidebar is open, refresh its file list in the
    /// background. Called when HEAD or the working tree changes (commits,
    /// saves, stages, ...), since the compare diffs base vs the worktree.
    fn queue_open_branch_compare_refresh(&mut self) {
        let target = self
            .compositor
            .explorer_mut()
            .filter(|explorer| explorer.is_branch_compare())
            .and_then(|explorer| {
                explorer
                    .branch_compare_base()
                    .map(|base| (explorer.current_dir().to_path_buf(), base.to_string()))
            });
        if let Some((repo_root, base)) = target {
            self.queue_branch_diff_refresh(repo_root, base);
        }
    }

    fn refresh_git_index_for_current_root(&mut self) {
        self.git_index_snapshot = GitIndexSnapshot::default();
        self.git_index_snapshot_root = None;
        self.git_index_loading = false;
        self.git_index_loading_root = None;
        self.git_index_requested_for_root = false;
        self.refresh_git_index_consumers();
        self.start_git_index_prefetch_if_possible();
    }

    fn queue_file_index_refresh(&mut self) {
        self.file_index_requested_for_root = true;
        let Some(runtime) = &self.file_index_runtime else {
            self.file_list = crate::project::collect_files_with_filter(
                &self.project_root,
                FileFilter::from_config(&self.config),
            );
            self.file_index_loading = false;
            return;
        };
        self.file_index_loading = true;
        if runtime
            .command_tx
            .send(FileIndexRuntimeCommand::Refresh {
                project_root: self.project_root.clone(),
                filter: FileFilter::from_config(&self.config),
            })
            .is_err()
        {
            self.file_index_loading = false;
            self.file_index_requested_for_root = false;
        }
    }

    fn start_lazy_file_index_prefetch_if_possible(&mut self) {
        if self.config.performance.file_index.mode != FileIndexMode::Lazy {
            return;
        }
        if self.file_index_loading || self.file_index_requested_for_root {
            return;
        }

        let Some(command_tx) = self
            .file_index_runtime
            .as_ref()
            .map(|runtime| runtime.command_tx.clone())
        else {
            return;
        };

        self.file_index_requested_for_root = true;
        self.file_index_loading = true;
        if command_tx
            .send(FileIndexRuntimeCommand::Refresh {
                project_root: self.project_root.clone(),
                filter: FileFilter::from_config(&self.config),
            })
            .is_err()
        {
            self.file_index_loading = false;
            self.file_index_requested_for_root = false;
        }
    }

    fn ensure_file_index_started_if_needed(&mut self) {
        if self.config.performance.file_index.mode != FileIndexMode::Lazy {
            return;
        }
        if self.file_index_loading || self.file_index_requested_for_root {
            return;
        }
        self.queue_file_index_refresh();
    }

    /// Re-index every time a file/command/symbol/search picker opens so files
    /// created since the last open — by the agent, the terminal, or the editor
    /// itself — show up. The picker renders the cached `file_list` immediately;
    /// `poll_file_index_runtime` swaps in the fresh list and refreshes the open
    /// palette once the background scan completes. The runtime coalesces
    /// overlapping refreshes, so re-queueing while one is in flight is cheap.
    ///
    /// Unlike [`Self::ensure_file_index_started_if_needed`] (used by the
    /// high-frequency markdown link hover, which only needs the index to
    /// exist), this always rescans — callers are explicit user gestures.
    ///
    /// Re-queueing while a scan is already in flight is intentional: the
    /// runtime coalesces requests and reruns after the current pass, so the
    /// rescan that lands is guaranteed to have started after this call and
    /// therefore sees the just-created file.
    fn refresh_file_index_for_picker(&mut self) {
        self.queue_file_index_refresh();
    }

    fn refresh_file_index_consumers(&mut self) {
        if let Some(palette) = self.compositor.palette_mut() {
            palette.set_file_entries(self.file_list.clone());
            palette.refresh_after_file_entries_update(
                &self.registry,
                &self.editor.language_registry,
                &self.config,
            );
        }
        self.refresh_markdown_link_hover();
    }

    fn poll_file_index_runtime(&mut self) {
        let mut drained_events = Vec::new();
        if let Some(runtime) = &self.file_index_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                drained_events.push(event);
            }
        }

        let mut updated = false;
        for event in drained_events {
            match event {
                FileIndexRuntimeEvent::Ready {
                    project_root,
                    files,
                } => {
                    if project_root != self.project_root {
                        continue;
                    }
                    self.file_list = files;
                    self.file_index_loading = false;
                    self.file_index_requested_for_root = true;
                    updated = true;
                }
            }
        }

        if updated {
            self.refresh_file_index_consumers();
        }
    }

    fn refresh_file_index_for_current_root(&mut self) {
        match self.config.performance.file_index.mode {
            FileIndexMode::Eager => {
                self.file_list = crate::project::collect_files_with_filter(
                    &self.project_root,
                    FileFilter::from_config(&self.config),
                );
                self.file_index_loading = false;
                self.file_index_requested_for_root = true;
                self.refresh_file_index_consumers();
            }
            FileIndexMode::Lazy => {
                self.file_list.clear();
                self.file_index_loading = false;
                self.file_index_requested_for_root = false;
                self.refresh_file_index_consumers();
            }
        }
        self.start_lazy_file_index_prefetch_if_possible();
    }

    fn poll_git_runtime(&mut self) {
        let mut drained_events = Vec::new();
        if let Some(runtime) = &self.git_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                drained_events.push(event);
            }
        }

        let mut should_refresh_git_index = false;
        for event in drained_events {
            match event {
                GitRuntimeEvent::FileStatusMapUpdated(map) => {
                    self.git_status_cache = map;
                    if let Some(explorer) = self.compositor.explorer_mut() {
                        explorer.set_git_status_map(&self.git_status_cache);
                    }
                    if let Some(popup) = self.compositor.explorer_popup_mut() {
                        popup.set_git_status_map(&self.git_status_cache);
                    }
                    if let Some(palette) = self.compositor.palette_mut() {
                        palette.set_git_status_map(&self.git_status_cache);
                    }
                    should_refresh_git_index = true;
                }
                GitRuntimeEvent::MultiFileStatusMapUpdated(repo_maps) => {
                    self.git_status_cache.clear();
                    for (repo_root, map) in repo_maps {
                        let repo_name = repo_root
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        for (path, status) in map {
                            let key = format!("{}/{}", repo_name, path);
                            self.git_status_cache.insert(key, status);
                        }
                    }
                    if let Some(explorer) = self.compositor.explorer_mut() {
                        explorer.set_git_status_map(&self.git_status_cache);
                    }
                    if let Some(popup) = self.compositor.explorer_popup_mut() {
                        popup.set_git_status_map(&self.git_status_cache);
                    }
                    if let Some(palette) = self.compositor.palette_mut() {
                        palette.set_git_status_map(&self.git_status_cache);
                    }
                    should_refresh_git_index = true;
                }
                GitRuntimeEvent::DocumentGutterUpdated { doc_id, gutter } => {
                    self.editor.set_git_gutter_for_doc(doc_id, gutter);
                }
            }
        }

        if should_refresh_git_index {
            self.queue_git_index_refresh_if_idle();
            // The compare sidebar diffs against the live working tree, so
            // status changes (saves, stages, ...) also change its contents.
            self.queue_open_branch_compare_refresh();
        }
    }

    /// Kick off a non-blocking `git push` on a worker thread (lazygit-style).
    /// The result is reported in the status bar via `poll_git_push`.
    fn spawn_git_push(&mut self) {
        if self.git_push_in_flight {
            self.editor.message = Some("git push: already in progress".to_string());
            return;
        }
        let repo_root = self.active_buffer_repo_root();
        let tx = self.git_push_tx.clone();
        if std::thread::Builder::new()
            .name("gargo-git-push".to_string())
            .spawn(move || {
                let result = crate::command::git::git_push_in(Some(&repo_root));
                let message = match result {
                    Ok(message) => message,
                    Err(err) => err,
                };
                let _ = tx.send(message);
            })
            .is_err()
        {
            self.editor.message = Some("git push: failed to start".to_string());
            return;
        }
        self.git_push_in_flight = true;
        self.editor.message = Some("git push: pushing...".to_string());
    }

    /// Drain finished background `git push` results and surface them in the
    /// status bar.
    fn poll_git_push(&mut self) {
        while let Ok(message) = self.git_push_rx.try_recv() {
            self.git_push_in_flight = false;
            self.editor.message = Some(message);
        }
    }

    fn poll_git_view_diff_runtime(&mut self) {
        let mut drained_events = Vec::new();
        if let Some(runtime) = &self.git_view_diff_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                drained_events.push(event);
            }
        }

        if let Some(git_view) = self.compositor.git_view_mut() {
            for event in drained_events {
                git_view.on_diff_event(event);
            }
        }
    }

    fn poll_commit_log_runtime(&mut self) {
        let mut drained_events: Vec<CommitLogEvent> = Vec::new();
        if let Some(runtime) = &self.commit_log_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                drained_events.push(event);
            }
        }

        if let Some(commit_log) = self.compositor.commit_log_mut() {
            for event in drained_events {
                commit_log.apply_event(event);
            }
        }
    }

    fn start_home_screen_update_check_if_needed(&mut self) {
        if !self.home_screen_active || self.home_screen_update_check_requested {
            return;
        }

        self.home_screen_update_check_requested = true;
        match Self::build_update_check_runtime() {
            Ok(runtime) => {
                self.update_check_runtime = Some(runtime);
            }
            Err(err) => {
                debug_log!(
                    &self.config,
                    "home screen update check runtime failed to start: {}",
                    err
                );
            }
        }
    }

    fn poll_update_check_runtime(&mut self) {
        let mut latest_result = None;
        if let Some(runtime) = &self.update_check_runtime {
            while let Ok(event) = runtime.event_rx.try_recv() {
                match event {
                    UpdateCheckRuntimeEvent::Ready(result) => latest_result = Some(result),
                }
            }
        }

        let Some(result) = latest_result else {
            return;
        };
        self.update_check_runtime = None;

        match result {
            Ok(status) => {
                self.home_screen_update_notice = home_screen_update_notice_from_status(&status);
                let cache = UpdateCheckCache::from_status(&status, unix_timestamp_secs());
                if let Err(err) = write_update_check_cache(&app_data_dir(), &cache) {
                    debug_log!(
                        &self.config,
                        "failed to persist update check cache: {}",
                        err
                    );
                }
            }
            Err(err) => {
                debug_log!(&self.config, "home screen update check failed: {}", err);
            }
        }
    }

    fn rebuild_registry_and_plugin_host(&mut self) -> Option<String> {
        let mut registry = CommandRegistry::new();
        crate::command::registry::register_builtins(&mut registry);

        let mut plugin_error = None;
        self.plugin_host = match build_plugin_host(&self.config, &self.project_root) {
            Ok(host) => host,
            Err(e) => {
                debug_log!(&self.config, "plugin host init failed: {}", e);
                plugin_error = Some(e);
                PluginHost::new(Vec::new())
            }
        };

        registry.register_plugin_commands(self.plugin_host.command_specs());
        self.registry = registry;
        plugin_error
    }

    fn can_collect_count_prefix(&self) -> bool {
        matches!(self.editor.mode, mode::Mode::Normal | mode::Mode::Visual)
            && self.key_state == KeyState::Normal
    }

    fn collect_count_prefix(&mut self, key_event: crossterm::event::KeyEvent) -> bool {
        if !self.can_collect_count_prefix() || !key_event.modifiers.is_empty() {
            self.pending_count = None;
            return false;
        }

        match key_event.code {
            KeyCode::Char(c @ '1'..='9') => {
                let digit = (c as u8 - b'0') as usize;
                let next = self
                    .pending_count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit);
                self.pending_count = Some(next);
                true
            }
            KeyCode::Char('0') if self.pending_count.is_some() => {
                let next = self.pending_count.unwrap_or(0).saturating_mul(10);
                self.pending_count = Some(next);
                true
            }
            _ => false,
        }
    }

    /// Width the text wraps at, or 0 when soft wrap is off — display-line
    /// motions then behave like their buffer-line counterparts.
    fn wrapped_text_width(&self) -> usize {
        if self.config.wrap {
            self.last_text_width
        } else {
            0
        }
    }

    /// Scroll the active buffer by `delta` rows — wrapped rows when soft wrap
    /// is on, buffer lines otherwise — so the wheel moves the same visual
    /// distance either way.
    fn scroll_active_buffer(&mut self, delta: isize, view_height: usize, text_width: usize) {
        let wrap = self.config.wrap;
        let buffer = self.editor.active_buffer_mut();
        if wrap {
            buffer.scroll_viewport_wrapped(delta, view_height, text_width);
        } else {
            buffer.scroll_viewport(delta, view_height);
        }
    }

    fn command_display(&self) -> String {
        match self.pending_count {
            Some(count) => format!("{count}{}", self.key_state.display_prefix()),
            None => self.key_state.display_prefix().to_string(),
        }
    }

    fn dispatch_resolved_key_action(&mut self, action: Action) -> bool {
        let Some(count) = self.pending_count.take() else {
            return self.dispatch_action(action);
        };

        match action {
            Action::Core(core_action) => match Self::count_behavior(&core_action) {
                Some(CountBehavior::Repeat) => {
                    for _ in 0..count {
                        if self.dispatch_action(Action::Core(core_action.clone())) {
                            return true;
                        }
                    }
                    false
                }
                Some(CountBehavior::LineSelect) => {
                    if self.dispatch_action(Action::Core(CoreAction::SelectLine)) {
                        return true;
                    }
                    for _ in 1..count {
                        if self.dispatch_action(Action::Core(CoreAction::ExtendLineSelection)) {
                            return true;
                        }
                    }
                    false
                }
                Some(CountBehavior::AbsoluteLineJump) => self.dispatch_action(Action::Core(
                    CoreAction::MoveToLineNumber(count.saturating_sub(1)),
                )),
                None => self.dispatch_action(Action::Core(core_action)),
            },
            _ => self.dispatch_action(action),
        }
    }

    fn resolve_contextual_key_action(
        &mut self,
        key_event: crossterm::event::KeyEvent,
    ) -> Option<Action> {
        if self.editor.mode != mode::Mode::Normal
            || self.key_state != KeyState::Normal
            || self.pending_count.is_some()
        {
            return None;
        }
        if !key_event.modifiers.is_empty() {
            return None;
        }

        match key_event.code {
            KeyCode::Char('r') if self.is_active_in_editor_diff_buffer() => Some(Action::App(
                AppAction::Workspace(WorkspaceAction::RefreshInEditorDiffView),
            )),
            _ => None,
        }
    }

    fn layout_dims(&self) -> (usize, usize) {
        (self.last_term_cols, self.last_term_rows)
    }

    fn sync_focused_window_to_active_buffer(&mut self) {
        let active_id = self.editor.active_buffer().id;
        self.compositor.set_focused_buffer(active_id);
    }

    fn sync_active_buffer_to_focused_window(&mut self) {
        let focused_id = self.compositor.focused_buffer_id();
        if focused_id != 0 {
            let _ = self.editor.switch_to_buffer(focused_id);
        }
    }

    /// Close whichever sidebar (Explorer, Git view, or Commit log) is open.
    /// A closed Explorer is stashed whole so Ctrl+0 can restore it with its
    /// selection intact. Returns true when something was actually closed.
    fn close_active_sidebar(&mut self) -> bool {
        if let Some(explorer) = self.compositor.close_explorer() {
            self.stash_closed_explorer(explorer);
            return true;
        }
        if self.compositor.has_git_view() {
            self.compositor.close_git_view();
            return true;
        }
        if self.compositor.has_commit_log() {
            self.compositor.close_commit_log();
            return true;
        }
        false
    }

    /// Stash a just-closed Explorer whole, so Ctrl+0 can bring it back with
    /// its selection and scroll position preserved. Also records the last
    /// dir + selection for regular/changed-files Explorers so a fresh open
    /// (when there is no stash to restore) still lands in the right spot.
    fn stash_closed_explorer(&mut self, explorer: Explorer) {
        if !explorer.is_branch_compare() {
            self.last_explorer_dir = Some(explorer.current_dir().to_path_buf());
            self.last_explorer_selected = explorer.selected_name().map(|s| s.to_string());
        }
        self.stashed_explorer = Some(explorer);
    }

    /// Take the stashed Explorer if its kind matches `variant` — used by
    /// Ctrl+0 to restore the last sidebar with focus intact.
    fn take_stashed_explorer_matching(&mut self, variant: LastUsedSidebar) -> Option<Explorer> {
        let matches = match (&self.stashed_explorer, variant) {
            (Some(e), LastUsedSidebar::ExplorerRegular) => {
                !e.is_changed_only() && !e.is_branch_compare()
            }
            (Some(e), LastUsedSidebar::ExplorerChangedFiles) => e.is_changed_only(),
            (Some(e), LastUsedSidebar::BranchCompare) => e.is_branch_compare(),
            _ => false,
        };
        if matches {
            self.stashed_explorer.take()
        } else {
            None
        }
    }

    fn close_active_buffer_with_reconciliation(
        &mut self,
        force: bool,
    ) -> Result<ClosedBufferInfo, String> {
        let closing_doc_id = self.editor.active_buffer().id;
        let closing_path = self.editor.active_buffer().file_path.clone();
        let commit_outcome = self.finalize_git_commit_buffer_on_close(closing_doc_id);
        let force_close = force || commit_outcome.is_some();
        if !force_close {
            self.editor.close_active_buffer()?;
        } else {
            self.editor.force_close_active_buffer();
        }
        let committed = commit_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.committed);
        if let Some(outcome) = commit_outcome {
            self.editor.message = Some(outcome.message);
        }
        let replacement_id = self.editor.active_buffer().id;
        self.compositor
            .replace_window_buffer_refs(closing_doc_id, replacement_id);
        self.compositor.set_focused_buffer(replacement_id);
        // A successful commit changes HEAD and the index, so refresh the git
        // view, status gutters, and active-doc diff state to reflect the new
        // state immediately rather than waiting for the next poll.
        if committed {
            self.queue_git_index_refresh();
            self.queue_git_status_refresh(true);
            self.queue_active_doc_git_refresh(true);
            self.queue_open_branch_compare_refresh();
        }
        Ok(ClosedBufferInfo {
            doc_id: closing_doc_id,
            path: closing_path,
        })
    }

    fn prune_in_editor_diff_buffers(&mut self) {
        self.in_editor_diff_buffers
            .retain(|buffer_id, _| self.editor.buffer_by_id(*buffer_id).is_some());
    }

    fn prune_git_commit_buffers(&mut self) {
        self.git_commit_buffers
            .retain(|buffer_id, _| self.editor.buffer_by_id(*buffer_id).is_some());
    }

    fn finalize_git_commit_buffer_on_close(&mut self, doc_id: usize) -> Option<GitCommitOutcome> {
        let state = self.git_commit_buffers.remove(&doc_id)?;
        let raw_message = self
            .editor
            .buffer_by_id(doc_id)
            .map(|doc| doc.rope.to_string())
            .unwrap_or_default();

        let cleaned = match crate::command::git::git_strip_commit_message_in(
            &state.project_root,
            &raw_message,
        ) {
            Ok(message) => message,
            Err(err) => {
                let _ = std::fs::remove_file(&state.commit_editmsg_path);
                return Some(GitCommitOutcome::aborted(format!(
                    "Commit aborted: {}",
                    err
                )));
            }
        };

        if cleaned.trim().is_empty() {
            let _ = std::fs::remove_file(&state.commit_editmsg_path);
            return Some(GitCommitOutcome::aborted(
                "Commit aborted: empty commit message".to_string(),
            ));
        }

        let payload = format!("{}\n", cleaned);
        if let Err(err) = std::fs::write(&state.commit_editmsg_path, payload) {
            let _ = std::fs::remove_file(&state.commit_editmsg_path);
            return Some(GitCommitOutcome::aborted(format!("Commit failed: {}", err)));
        }

        let result = crate::command::git::git_commit_with_message_file_in(
            &state.project_root,
            &state.commit_editmsg_path,
        );
        let _ = std::fs::remove_file(&state.commit_editmsg_path);
        match result {
            Ok(summary) => Some(GitCommitOutcome::committed(summary)),
            Err(err) => Some(GitCommitOutcome::aborted(format!("Commit failed: {}", err))),
        }
    }

    fn resolve_close_confirmation(&mut self, key_event: crossterm::event::KeyEvent) {
        self.close_confirm = false;
        let is_ctrl_c = key_event.modifiers.contains(KeyModifiers::CONTROL)
            && key_event.code == KeyCode::Char('c');
        if is_ctrl_c {
            if let Ok(closed) = self.close_active_buffer_with_reconciliation(true) {
                self.emit_plugin_event(PluginEvent::BufferClosed {
                    doc_id: closed.doc_id,
                    path: closed.path,
                });
                self.emit_plugin_event(PluginEvent::BufferActivated {
                    doc_id: self.editor.active_buffer().id,
                });
                self.prune_in_editor_diff_buffers();
                self.prune_search_results_buffers();
                self.prune_git_commit_buffers();
            }
            self.editor.message = None;
        } else {
            self.editor.message = Some(CLOSE_ABORTED_MESSAGE.to_string());
        }
    }

    fn queue_insert_edit_jump_line(&mut self) {
        if self.editor.mode != mode::Mode::Insert || self.suspend_jump_recording {
            return;
        }
        let location = self.editor.current_jump_location();
        let exists = self
            .pending_edit_jump_locations
            .iter()
            .any(|loc| loc.doc_id == location.doc_id && loc.line == location.line);
        if !exists {
            self.pending_edit_jump_locations.push(location);
        }
    }

    fn flush_pending_edit_jump_lines(&mut self) {
        if self.suspend_jump_recording || self.pending_edit_jump_locations.is_empty() {
            self.pending_edit_jump_locations.clear();
            return;
        }
        for location in self.pending_edit_jump_locations.drain(..) {
            self.editor.push_jump_location(location);
        }
    }

    fn flush_insert_transaction_if_active(&mut self) {
        if self.editor.mode == mode::Mode::Insert {
            self.editor.active_buffer_mut().flush_transaction();
            self.flush_pending_edit_jump_lines();
        }
    }

    fn record_jump_transition_if_needed(&mut self, before: JumpLocation, after: JumpLocation) {
        if self.suspend_jump_recording {
            return;
        }
        self.editor.record_jump_transition(before, after);
    }

    fn jump_location_label_base(&self, location: &JumpLocation) -> String {
        match &location.file_path {
            Some(path) => {
                let rel = path
                    .strip_prefix(&self.project_root)
                    .unwrap_or(path)
                    .display()
                    .to_string();
                format!("{}:{}:{}", rel, location.line + 1, location.char_col + 1)
            }
            None => format!(
                "[scratch#{}]:{}:{}",
                location.doc_id,
                location.line + 1,
                location.char_col + 1
            ),
        }
    }

    fn is_jump_word_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    fn jump_word_under_char(line: &str, char_col: usize) -> Option<String> {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            return None;
        }
        let idx = char_col.min(chars.len().saturating_sub(1));
        if !Self::is_jump_word_char(chars[idx]) {
            return None;
        }
        let mut start = idx;
        while start > 0 && Self::is_jump_word_char(chars[start - 1]) {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < chars.len() && Self::is_jump_word_char(chars[end]) {
            end += 1;
        }
        Some(chars[start..end].iter().collect())
    }

    fn jump_line_text_from_preview_line(preview_line: &str) -> Option<&str> {
        let (_, right) = preview_line.split_once('|')?;
        Some(right.strip_prefix(' ').unwrap_or(right))
    }

    fn jump_label_for_location(
        &self,
        location: &JumpLocation,
        target_line_text: Option<&str>,
    ) -> String {
        let base = self.jump_location_label_base(location);
        let Some(line) = target_line_text else {
            return base;
        };
        let Some(word) = Self::jump_word_under_char(line, location.char_col) else {
            return base;
        };
        format!("{}  {}", base, word)
    }

    fn jump_preview_lines_for_location(
        &self,
        location: &JumpLocation,
    ) -> (Vec<String>, Option<usize>) {
        let mut lines = Vec::new();
        lines.push(self.jump_location_label_base(location));

        if let Some(doc) = self
            .editor
            .buffers()
            .iter()
            .find(|d| d.id == location.doc_id)
        {
            let total = doc.rope.len_lines();
            if total == 0 {
                return (lines, None);
            }
            let target_line = location.line.min(total.saturating_sub(1));
            let start = target_line.saturating_sub(3);
            let end = (target_line + 4).min(total);
            let mut target_preview_line = None;
            for line_idx in start..end {
                let text = doc
                    .rope
                    .line(line_idx)
                    .to_string()
                    .trim_end_matches('\n')
                    .to_string();
                if line_idx == target_line {
                    target_preview_line = Some(lines.len());
                }
                lines.push(format!("{:>5} | {}", line_idx + 1, text));
            }
            return (lines, target_preview_line);
        }

        if let Some(path) = &location.file_path
            && let Ok(content) = std::fs::read_to_string(path)
        {
            let file_lines: Vec<&str> = content.lines().collect();
            if !file_lines.is_empty() {
                let target_line = location.line.min(file_lines.len().saturating_sub(1));
                let start = target_line.saturating_sub(3);
                let end = (target_line + 4).min(file_lines.len());
                let mut target_preview_line = None;
                for (line_idx, text) in file_lines.iter().enumerate().take(end).skip(start) {
                    if line_idx == target_line {
                        target_preview_line = Some(lines.len());
                    }
                    lines.push(format!("{:>5} | {}", line_idx + 1, text));
                }
                return (lines, target_preview_line);
            }
        }
        (lines, None)
    }

    fn lsp_location_label_base(&self, path: &Path, line: usize, char_col: usize) -> String {
        let rel = path
            .strip_prefix(&self.project_root)
            .unwrap_or(path)
            .display()
            .to_string();
        format!("{}:{}:{}", rel, line + 1, char_col + 1)
    }

    /// Inverse of [`Self::char_col_from_utf16`]: utf16 code-unit column of the
    /// given char column within `line`.
    fn utf16_col_from_char(line: &str, char_col: usize) -> usize {
        line.chars().take(char_col).map(char::len_utf16).sum()
    }

    fn char_col_from_utf16(line: &str, character_utf16: usize) -> usize {
        let mut utf16_col = 0usize;
        for (char_col, ch) in line.chars().enumerate() {
            if utf16_col >= character_utf16 {
                return char_col;
            }
            let next = utf16_col + ch.len_utf16();
            if next > character_utf16 {
                return char_col;
            }
            utf16_col = next;
        }
        line.chars().count()
    }

    fn reference_preview_lines_for_location(
        &self,
        path: &Path,
        line: usize,
        character_utf16: usize,
    ) -> (Vec<String>, Option<usize>, usize) {
        self.reference_preview_lines_with_column(path, line, character_utf16, |line_text| {
            Self::char_col_from_utf16(line_text, character_utf16)
        })
    }

    fn reference_preview_lines_for_char_location(
        &self,
        path: &Path,
        line: usize,
        char_col: usize,
    ) -> (Vec<String>, Option<usize>, usize) {
        self.reference_preview_lines_with_column(path, line, char_col, |_| char_col)
    }

    /// Shared preview builder. `fallback_char_col` is used when the file can't
    /// be read; otherwise `resolve_char_col` maps the target line's text to the
    /// char column the preview should highlight.
    fn reference_preview_lines_with_column(
        &self,
        path: &Path,
        line: usize,
        fallback_char_col: usize,
        resolve_char_col: impl Fn(&str) -> usize,
    ) -> (Vec<String>, Option<usize>, usize) {
        let mut target_char_col = fallback_char_col;
        let mut lines = Vec::new();

        if let Ok(content) = std::fs::read_to_string(path) {
            let file_lines: Vec<&str> = content.lines().collect();
            if !file_lines.is_empty() {
                let target_line = line.min(file_lines.len().saturating_sub(1));
                target_char_col = resolve_char_col(file_lines[target_line]);
                lines.push(self.lsp_location_label_base(path, line, target_char_col));

                let start = target_line.saturating_sub(3);
                let end = (target_line + 4).min(file_lines.len());
                let mut target_preview_line = None;
                for (line_idx, text) in file_lines.iter().enumerate().take(end).skip(start) {
                    if line_idx == target_line {
                        target_preview_line = Some(lines.len());
                    }
                    lines.push(format!("{:>5} | {}", line_idx + 1, text));
                }
                return (lines, target_preview_line, target_char_col);
            }
        }

        lines.push(self.lsp_location_label_base(path, line, target_char_col));
        (lines, None, target_char_col)
    }

    fn reference_label_for_location(
        &self,
        path: &Path,
        line: usize,
        char_col: usize,
        target_line_text: Option<&str>,
    ) -> String {
        let base = self.lsp_location_label_base(path, line, char_col);
        let Some(line_text) = target_line_text else {
            return base;
        };
        let Some(word) = Self::jump_word_under_char(line_text, char_col) else {
            return base;
        };
        format!("{}  {}", base, word)
    }

    fn open_lsp_references_picker(
        &mut self,
        caller_label: String,
        locations: Vec<LspPickerLocation>,
    ) {
        let entries: Vec<ReferencePickerEntry> = locations
            .into_iter()
            .map(|location| {
                let (preview_lines, target_preview_line, target_char_col) = self
                    .reference_preview_lines_for_location(
                        &location.path,
                        location.line,
                        location.character_utf16,
                    );
                let target_line_text = target_preview_line
                    .and_then(|line_idx| preview_lines.get(line_idx))
                    .and_then(|line| Self::jump_line_text_from_preview_line(line));
                let label = self.reference_label_for_location(
                    &location.path,
                    location.line,
                    target_char_col,
                    target_line_text,
                );

                ReferencePickerEntry {
                    label,
                    path: location.path.clone(),
                    line: location.line,
                    character_utf16: location.character_utf16,
                    preview_lines,
                    source_path: Some(location.path.to_string_lossy().to_string()),
                    target_preview_line,
                    target_char_col,
                }
            })
            .collect();

        if entries.is_empty() {
            self.editor.message = Some("No references found".to_string());
            return;
        }

        let palette = Palette::new_reference_picker(caller_label, entries);
        self.push_palette(palette);
    }

    /// Open a modal palette and explicitly dismiss any completion request at
    /// the current cursor. The compositor owns the popup, while the LSP plugin
    /// owns async request/cache state; both layers must be notified so a
    /// response that arrives after the palette closes cannot resurrect it.
    fn push_palette(&mut self, palette: Palette) {
        let active_context = {
            let document = self.editor.active_buffer();
            document.file_path.as_deref().and_then(|path| {
                let uri = crate::command::lsp::path_to_file_uri(path)?;
                let (line, character_utf16) = document.cursor_position_utf16();
                Some(LspCompletionContext {
                    uri,
                    generation: document.version,
                    line,
                    character_utf16,
                })
            })
        };
        let dismissed_context = self.compositor.push_palette(palette).or(active_context);
        if let Some(context) = dismissed_context {
            self.emit_plugin_event(PluginEvent::LspCompletionClosed { context });
        }
    }

    fn open_lsp_symbol_picker(&mut self, caller_label: String, symbols: Vec<LspSymbolPickerEntry>) {
        let entries = symbols
            .into_iter()
            .map(|symbol| {
                let (preview_lines, target_preview_line, target_char_col) = self
                    .reference_preview_lines_for_location(
                        &symbol.path,
                        symbol.line,
                        symbol.character_utf16,
                    );
                let location =
                    self.lsp_location_label_base(&symbol.path, symbol.line, target_char_col);
                ReferencePickerEntry {
                    label: format!("{}  {}", symbol.label, location),
                    path: symbol.path.clone(),
                    line: symbol.line,
                    character_utf16: symbol.character_utf16,
                    preview_lines,
                    source_path: Some(symbol.path.to_string_lossy().to_string()),
                    target_preview_line,
                    target_char_col,
                }
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            self.editor.message = Some("No symbols found".to_string());
        } else {
            self.push_palette(Palette::new_reference_picker(caller_label, entries));
        }
    }

    fn open_lsp_diagnostics_picker(
        &mut self,
        caller_label: String,
        diagnostics: Vec<LspDiagnosticPickerEntry>,
    ) {
        let entries = diagnostics
            .into_iter()
            .map(|diagnostic| {
                let (mut preview_lines, target_preview_line, target_char_col) = self
                    .reference_preview_lines_for_location(
                        &diagnostic.path,
                        diagnostic.line,
                        diagnostic.character_utf16,
                    );
                if !diagnostic.detail_lines.is_empty() {
                    preview_lines.push(String::new());
                    preview_lines.extend(diagnostic.detail_lines);
                }
                ReferencePickerEntry {
                    label: diagnostic.label,
                    path: diagnostic.path.clone(),
                    line: diagnostic.line,
                    character_utf16: diagnostic.character_utf16,
                    preview_lines,
                    source_path: Some(diagnostic.path.to_string_lossy().to_string()),
                    target_preview_line,
                    target_char_col,
                }
            })
            .collect();
        self.push_palette(Palette::new_reference_picker(caller_label, entries));
    }

    fn refresh_markdown_link_hover(&mut self) {
        if self.editor.mode != mode::Mode::Insert || !self.compositor.can_show_markdown_link_hover()
        {
            self.compositor.close_markdown_link_hover();
            return;
        }

        let (doc_path, typed_fragment) = {
            let active_doc = self.editor.active_buffer();
            let Some(doc_path) = active_doc.file_path.as_ref() else {
                self.compositor.close_markdown_link_hover();
                return;
            };
            if !is_markdown_file(&self.editor, doc_path) {
                self.compositor.close_markdown_link_hover();
                return;
            }

            let Some(edit_ctx) = link_edit_context_at_cursor(active_doc) else {
                self.compositor.close_markdown_link_hover();
                return;
            };
            (doc_path.clone(), edit_ctx.typed_fragment)
        };

        self.ensure_file_index_started_if_needed();
        let candidates = ranked_markdown_link_candidates(
            &self.file_list,
            &self.project_root,
            &doc_path,
            &typed_fragment,
            50,
        );
        if candidates.is_empty() {
            self.compositor.close_markdown_link_hover();
        } else {
            self.compositor
                .set_markdown_link_hover_candidates(candidates);
        }
    }

    fn apply_markdown_link_completion(&mut self, candidate: &str) {
        let Some(edit_ctx) = link_edit_context_at_cursor(self.editor.active_buffer()) else {
            self.compositor.close_markdown_link_hover();
            return;
        };

        let replace_start = edit_ctx.path_start_char;
        let replace_end = edit_ctx.cursor_char;
        if replace_start > replace_end {
            self.compositor.close_markdown_link_hover();
            return;
        }

        let doc = self.editor.active_buffer_mut();
        doc.delete_range(replace_start, replace_end);
        doc.insert_text_at(replace_start, candidate);
        doc.cursors[0] = replace_start + candidate.chars().count();
        doc.clear_anchor();

        self.editor.mark_highlights_dirty();
        self.emit_plugin_event(PluginEvent::BufferChanged {
            doc_id: self.editor.active_buffer().id,
        });
        self.queue_active_doc_git_refresh(false);
    }

    fn apply_lsp_completion_item(&mut self, item: &LspCompletionItem) {
        self.cancel_lsp_snippet_session();
        self.compositor.close_lsp_completion();
        self.flush_insert_transaction_if_active();

        let (primary_range, primary_source) = {
            let document = self.editor.active_buffer();
            if let Some(text_edit) = &item.text_edit {
                let range = item.insert_range.unwrap_or(text_edit.range);
                let Some(range) = lsp_range_to_char_range(document, range) else {
                    self.editor.message =
                        Some("LSP completion returned an invalid text edit".into());
                    return;
                };
                (range, text_edit.new_text.as_str())
            } else {
                let cursor = document.cursor();
                let is_completion_word = |character: char| {
                    character.is_alphanumeric() || character == '_' || character == '$'
                };
                let mut start = cursor;
                while start > 0 && is_completion_word(document.rope.char(start - 1)) {
                    start -= 1;
                }
                let mut end = cursor;
                while end < document.rope.len_chars() && is_completion_word(document.rope.char(end))
                {
                    end += 1;
                }
                (
                    (start, end),
                    item.insert_text.as_deref().unwrap_or(item.label.as_str()),
                )
            }
        };

        let expanded = if item.insert_text_format == Some(2) {
            expand_lsp_snippet(primary_source)
        } else {
            ExpandedLspSnippet {
                text: primary_source.to_string(),
                cursor_char_offset: primary_source.chars().count(),
                tabstops: Vec::new(),
            }
        };
        let primary_start = primary_range.0;
        let primary_cursor_offset = expanded.cursor_char_offset;
        let relative_tabstops = expanded.tabstops.clone();

        let mut edits = Vec::with_capacity(item.additional_text_edits.len() + 1);
        {
            let document = self.editor.active_buffer();
            for edit in &item.additional_text_edits {
                let Some((start, end)) = lsp_range_to_char_range(document, edit.range) else {
                    self.editor.message =
                        Some("LSP completion returned an invalid additional text edit".into());
                    return;
                };
                edits.push(PreparedLspCompletionEdit {
                    start,
                    end,
                    new_text: edit.new_text.clone(),
                    primary: false,
                });
            }
        }
        edits.push(PreparedLspCompletionEdit {
            start: primary_range.0,
            end: primary_range.1,
            new_text: expanded.text,
            primary: true,
        });

        if lsp_completion_edits_overlap(&edits) {
            self.editor.message = Some("LSP completion returned overlapping text edits".into());
            return;
        }

        let mut final_primary_start = primary_start as isize;
        for edit in edits.iter().filter(|edit| !edit.primary) {
            if edit.end <= primary_start {
                final_primary_start += edit.new_text.chars().count() as isize
                    - edit.end.saturating_sub(edit.start) as isize;
            }
        }
        let did_edit = edits
            .iter()
            .any(|edit| edit.start != edit.end || !edit.new_text.is_empty());

        // Applying from the end of the document towards the beginning keeps
        // all ranges in the coordinate space used by the LSP response.
        edits.sort_by(|left, right| {
            right
                .start
                .cmp(&left.start)
                .then_with(|| right.end.cmp(&left.end))
        });
        let insert_mode = self.editor.mode == mode::Mode::Insert;
        let document = self.editor.active_buffer_mut();
        document.begin_transaction();
        for edit in edits {
            if edit.start < edit.end {
                document.delete_range(edit.start, edit.end);
            }
            if !edit.new_text.is_empty() {
                document.insert_text_at(edit.start, &edit.new_text);
            }
        }
        let final_cursor = final_primary_start.max(0) as usize + primary_cursor_offset;
        document.set_cursor(final_cursor.min(document.rope.len_chars()));
        document.clear_anchor();
        let cursors_after = document.cursors.clone();
        document.history.update_cursors_after(&cursors_after);
        document.commit_transaction();

        let snippet_base = final_primary_start.max(0) as usize;
        let snippet_session = if item.insert_text_format == Some(2)
            && insert_mode
            && document.cursors.len() == 1
            && relative_tabstops.iter().any(|tabstop| tabstop.index != 0)
        {
            Some(LspSnippetSession {
                document_id: document.id,
                document_path: document.file_path.clone(),
                expected_version: document.version,
                tabstops: relative_tabstops
                    .into_iter()
                    .map(|tabstop| LspSnippetTabstop {
                        index: tabstop.index,
                        ranges: tabstop
                            .ranges
                            .into_iter()
                            .map(|(start, end)| (snippet_base + start, snippet_base + end))
                            .collect(),
                    })
                    .collect(),
                active: 0,
            })
        } else {
            None
        };

        self.lsp_snippet_session = snippet_session;
        if self.lsp_snippet_session.is_some() {
            self.select_active_lsp_snippet_tabstop();
            self.editor.active_buffer_mut().begin_transaction();
        }

        if did_edit {
            self.editor.mark_highlights_dirty();
            self.emit_plugin_event(PluginEvent::BufferChanged {
                doc_id: self.editor.active_buffer().id,
            });
            self.record_recent_project_edit_for_active_buffer();
            self.queue_active_doc_git_refresh(false);
        }
    }

    fn cancel_lsp_snippet_session(&mut self) {
        let should_clear_selection = self.lsp_snippet_session.as_ref().is_some_and(|session| {
            let document = self.editor.active_buffer();
            document.id == session.document_id && document.file_path == session.document_path
        });
        self.lsp_snippet_session = None;
        if should_clear_selection && self.editor.active_buffer().has_selection() {
            self.editor.active_buffer_mut().clear_anchor();
        }
    }

    fn lsp_snippet_session_is_current(&self) -> bool {
        let Some(session) = self.lsp_snippet_session.as_ref() else {
            return false;
        };
        let document = self.editor.active_buffer();
        self.editor.mode == mode::Mode::Insert
            && document.id == session.document_id
            && document.file_path == session.document_path
            && document.version == session.expected_version
            && document.cursors.len() == 1
            && session.active < session.tabstops.len()
    }

    fn select_active_lsp_snippet_tabstop(&mut self) {
        if !self.lsp_snippet_session_is_current() {
            self.cancel_lsp_snippet_session();
            return;
        }
        let (start, end, final_tabstop) = self
            .lsp_snippet_session
            .as_ref()
            .and_then(|session| session.tabstops.get(session.active))
            .and_then(|tabstop| {
                tabstop
                    .ranges
                    .first()
                    .copied()
                    .map(|range| (range.0, range.1, tabstop.index == 0))
            })
            .expect("current snippet tabstop has a primary range");
        let document = self.editor.active_buffer_mut();
        let start = start.min(document.rope.len_chars());
        let end = end.min(document.rope.len_chars()).max(start);
        document.cursors = vec![end];
        document.selections = vec![if start < end {
            Some(Selection::head(start, end))
        } else {
            None
        }];
        if final_tabstop {
            document.cursors[0] = start;
            document.selections[0] = None;
        }
    }

    fn move_lsp_snippet_tabstop(&mut self, backwards: bool) -> bool {
        if !self.lsp_snippet_session_is_current() {
            self.cancel_lsp_snippet_session();
            return false;
        }
        // A completion list is correlated with the old cursor position. Once
        // Tab moves the snippet selection, keeping it visible would both be
        // stale and steal the next Tab from the snippet session.
        self.compositor.close_lsp_completion();
        self.compositor.close_markdown_link_hover();
        let session = self
            .lsp_snippet_session
            .as_mut()
            .expect("snippet session was checked");
        if backwards {
            if session.active == 0 {
                return true;
            }
            session.active -= 1;
        } else if session.active + 1 < session.tabstops.len() {
            session.active += 1;
        } else {
            self.cancel_lsp_snippet_session();
            return true;
        }
        let final_tabstop = session.tabstops[session.active].index == 0;
        self.select_active_lsp_snippet_tabstop();
        if final_tabstop {
            self.lsp_snippet_session = None;
        }
        true
    }

    fn lsp_snippet_edit_plan(&self, action: &CoreAction) -> Option<LspSnippetEditPlan> {
        if !self.lsp_snippet_session_is_current() {
            return None;
        }
        let session = self.lsp_snippet_session.as_ref()?;
        let tabstop = session.tabstops.get(session.active)?;
        if tabstop.index == 0 {
            return None;
        }
        let (placeholder_start, placeholder_end) = *tabstop.ranges.first()?;
        let document = self.editor.active_buffer();
        let (selection_start, selection_end) = match document.selection_range() {
            Some(range) if range == (placeholder_start, placeholder_end) => range,
            Some(_) => return None,
            None => {
                let cursor = document.cursor();
                if !(placeholder_start..=placeholder_end).contains(&cursor) {
                    return None;
                }
                (cursor, cursor)
            }
        };

        match action {
            CoreAction::InsertChar(character) if *character != '\t' => Some(LspSnippetEditPlan {
                start: selection_start,
                end: selection_end,
                inserted: character.to_string(),
            }),
            CoreAction::InsertText(text) => Some(LspSnippetEditPlan {
                start: selection_start,
                end: selection_end,
                inserted: normalize_lsp_snippet_input(text),
            }),
            CoreAction::DeleteBackward if selection_start < selection_end => {
                Some(LspSnippetEditPlan {
                    start: selection_start,
                    end: selection_end,
                    inserted: String::new(),
                })
            }
            CoreAction::DeleteBackward if selection_start > placeholder_start => {
                Some(LspSnippetEditPlan {
                    start: selection_start - 1,
                    end: selection_start,
                    inserted: String::new(),
                })
            }
            CoreAction::DeleteForward if selection_start < selection_end => {
                Some(LspSnippetEditPlan {
                    start: selection_start,
                    end: selection_end,
                    inserted: String::new(),
                })
            }
            CoreAction::DeleteForward if selection_start < placeholder_end => {
                Some(LspSnippetEditPlan {
                    start: selection_start,
                    end: selection_start + 1,
                    inserted: String::new(),
                })
            }
            _ => None,
        }
    }

    fn apply_lsp_snippet_edit(&mut self, action: &CoreAction) -> bool {
        let Some(plan) = self.lsp_snippet_edit_plan(action) else {
            return false;
        };
        let (active, active_number, old_ranges) = {
            let session = self
                .lsp_snippet_session
                .as_ref()
                .expect("snippet edit plan requires a session");
            (
                session.active,
                session.tabstops[session.active].index,
                session.tabstops[session.active].ranges.clone(),
            )
        };
        let (primary_start, primary_end) = old_ranges[0];
        let document = self.editor.active_buffer();
        let old_value = document.rope.slice(primary_start..primary_end).to_string();
        let relative_start = plan.start.saturating_sub(primary_start);
        let relative_end = plan.end.saturating_sub(primary_start);
        let old_chars = old_value.chars().collect::<Vec<_>>();
        if relative_start > relative_end || relative_end > old_chars.len() {
            self.cancel_lsp_snippet_session();
            return false;
        }
        let mut new_value = old_chars[..relative_start].iter().collect::<String>();
        new_value.push_str(&plan.inserted);
        new_value.extend(old_chars[relative_end..].iter());
        let inserted_chars = plan.inserted.chars().count();
        let new_cursor_relative = relative_start + inserted_chars;
        let new_len = new_value.chars().count();

        let mut replacements = old_ranges
            .iter()
            .copied()
            .map(|(start, end)| (start, end, new_len))
            .collect::<Vec<_>>();
        replacements.sort_unstable_by_key(|(start, _, _)| *start);
        if replacements
            .windows(2)
            .any(|ranges| ranges[0].1 > ranges[1].0)
        {
            self.cancel_lsp_snippet_session();
            return false;
        }

        self.queue_insert_edit_jump_line();
        {
            let document = self.editor.active_buffer_mut();
            document.clear_anchor();
            for (start, end, _) in replacements.iter().rev().copied() {
                if start < end {
                    document.delete_range(start, end);
                }
                if !new_value.is_empty() {
                    document.insert_text_at(start, &new_value);
                }
            }
        }

        let map_position = |position: usize| -> Option<usize> {
            let mut shift = 0isize;
            for (start, end, replacement_len) in &replacements {
                if position < *start {
                    break;
                }
                if position > *start && position < *end {
                    return None;
                }
                if position >= *end {
                    shift += *replacement_len as isize - end.saturating_sub(*start) as isize;
                }
            }
            Some((position as isize + shift).max(0) as usize)
        };
        let overlaps_replacement = |range: (usize, usize)| {
            replacements.iter().any(|(start, end, _)| {
                if range.0 == range.1 {
                    range.0 > *start && range.0 < *end
                } else {
                    range.0 < *end && *start < range.1
                }
            })
        };

        let session = self
            .lsp_snippet_session
            .as_mut()
            .expect("snippet session survives a compatible edit");
        let mut mapped_active_ranges = Vec::with_capacity(replacements.len());
        let mut shift = 0isize;
        for (start, end, replacement_len) in &replacements {
            let mapped_start = (*start as isize + shift).max(0) as usize;
            mapped_active_ranges.push((mapped_start, mapped_start + replacement_len));
            shift += *replacement_len as isize - end.saturating_sub(*start) as isize;
        }
        for (index, tabstop) in session.tabstops.iter_mut().enumerate() {
            if index == active {
                tabstop.ranges = mapped_active_ranges.clone();
                continue;
            }
            tabstop.ranges = tabstop
                .ranges
                .iter()
                .copied()
                .filter(|range| !overlaps_replacement(*range))
                .filter_map(|(start, end)| Some((map_position(start)?, map_position(end)?)))
                .collect();
        }
        session
            .tabstops
            .retain(|tabstop| !tabstop.ranges.is_empty());
        session.active = session
            .tabstops
            .iter()
            .position(|tabstop| tabstop.index == active_number)
            .unwrap_or_else(|| active.min(session.tabstops.len().saturating_sub(1)));

        let primary_start = session.tabstops[session.active].ranges[0].0;
        let document = self.editor.active_buffer_mut();
        document.cursors =
            vec![(primary_start + new_cursor_relative).min(document.rope.len_chars())];
        document.selections = vec![None];
        let cursors_after = document.cursors.clone();
        document.history.update_cursors_after(&cursors_after);
        session.expected_version = document.version;
        self.editor.mark_highlights_dirty();
        true
    }

    fn apply_lsp_workspace_edit(
        &mut self,
        edit: &crate::core::lsp_types::LspWorkspaceEdit,
    ) -> Result<(), String> {
        let changed =
            apply_lsp_workspace_edit_to_editor(&mut self.editor, &self.project_root, edit)?;
        self.editor.mark_highlights_dirty();
        for doc_id in &changed {
            self.emit_plugin_event(PluginEvent::BufferChanged { doc_id: *doc_id });
        }
        if changed.contains(&self.editor.active_buffer().id) {
            self.record_recent_project_edit_for_active_buffer();
            self.queue_active_doc_git_refresh(false);
        }
        Ok(())
    }

    fn save_active_buffer_now(&mut self, format_error: Option<String>) {
        let doc_id = self.editor.active_buffer().id;
        match self.editor.active_buffer_mut().save() {
            Ok(message) => {
                debug_log!(&self.config, "save: ok");
                self.editor.message = Some(match format_error {
                    Some(error) => format!("{message} (format-on-save skipped: {error})"),
                    None => message,
                });
                self.emit_plugin_event(PluginEvent::BufferSaved { doc_id });
            }
            Err(error) => {
                debug_log!(&self.config, "save: failed: {}", error);
                self.editor.message = Some(format!("Save failed: {error}"));
            }
        }
    }

    fn request_save_active_buffer(&mut self) {
        if !self.config.lsp.format_on_save || !self.plugin_host.has_command("lsp.format") {
            self.save_active_buffer_now(None);
            return;
        }

        let (document_id, generation, path) = {
            let document = self.editor.active_buffer();
            (document.id, document.version, document.file_path.clone())
        };
        let Some(path) = path else {
            self.save_active_buffer_now(None);
            return;
        };
        let Some(uri) = crate::command::lsp::path_to_file_uri(&path) else {
            self.save_active_buffer_now(Some("file URI could not be created".to_string()));
            return;
        };
        let mut context = crate::core::lsp_types::LspRequestContext::document(uri, generation);
        context.request_token = Some(self.next_lsp_save_request_token);
        self.next_lsp_save_request_token = self.next_lsp_save_request_token.wrapping_add(1).max(1);
        if self.pending_lsp_save.as_ref().is_some_and(|pending| {
            pending.document_id == document_id && pending.path == path && pending.context == context
        }) {
            self.editor.message = Some("Format-on-save is already pending".to_string());
            return;
        }
        self.pending_lsp_save = Some(PendingLspSave {
            document_id,
            path,
            context: context.clone(),
        });
        self.editor.message = Some("Formatting before save…".to_string());
        self.emit_plugin_event(PluginEvent::LspFormatBeforeSaveRequested {
            doc_id: document_id,
            context,
        });
    }

    fn finish_lsp_format_before_save(
        &mut self,
        context: crate::core::lsp_types::LspRequestContext,
        edit: Option<crate::core::lsp_types::LspWorkspaceEdit>,
        error: Option<String>,
    ) {
        if !self
            .pending_lsp_save
            .as_ref()
            .is_some_and(|pending| pending.context == context)
        {
            return;
        }
        let Some(pending) = self.pending_lsp_save.take() else {
            return;
        };
        let document = self.editor.active_buffer();
        let current_path = document.file_path.as_ref();
        if pending.context != context
            || document.id != pending.document_id
            || current_path != Some(&pending.path)
            || document.version != context.generation
            || context.uri.as_deref()
                != current_path
                    .and_then(|path| crate::command::lsp::path_to_file_uri(path))
                    .as_deref()
        {
            self.editor.message = Some(
                "Canceled stale format-on-save; the buffer was not written (save again)"
                    .to_string(),
            );
            return;
        }

        let format_error = if let Some(edit) = edit {
            self.apply_lsp_workspace_edit(&edit).err().or(error)
        } else {
            error
        };
        self.save_active_buffer_now(format_error);
    }

    fn open_jump_list_picker(&mut self) {
        let jump_entries = self.editor.jump_list_entries();
        let entries: Vec<JumpPickerEntry> = jump_entries
            .iter()
            .enumerate()
            .rev()
            .map(|(idx, location)| {
                let (preview_lines, target_preview_line) =
                    self.jump_preview_lines_for_location(location);
                let target_line_text = target_preview_line
                    .and_then(|line_idx| preview_lines.get(line_idx))
                    .and_then(|line| Self::jump_line_text_from_preview_line(line));
                let label = self.jump_label_for_location(location, target_line_text);
                JumpPickerEntry {
                    jump_index: idx,
                    label,
                    preview_lines,
                    source_path: location
                        .file_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string()),
                    target_preview_line,
                    target_char_col: location.char_col,
                }
            })
            .collect();
        let palette = Palette::new_jump_picker(entries);
        self.push_palette(palette);
    }

    fn symbol_preview_lines_for_line(&self, line: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let doc = self.editor.active_buffer();
        let total = doc.rope.len_lines();
        if total == 0 {
            return lines;
        }

        let line = line.min(total.saturating_sub(1));
        let start = line.saturating_sub(3);
        let end = (line + 4).min(total);
        for line_idx in start..end {
            let text = doc
                .rope
                .line(line_idx)
                .to_string()
                .trim_end_matches('\n')
                .to_string();
            lines.push(format!("{:>5} | {}", line_idx + 1, text));
        }
        lines
    }

    fn extract_symbol_entries(&self) -> Vec<(String, usize, usize, Vec<String>)> {
        let buf = self.editor.active_buffer();
        let Some(path) = &buf.file_path else {
            return Vec::new();
        };
        let path_str = path.to_string_lossy();
        let Some(lang_def) = self.editor.language_registry.detect_by_extension(&path_str) else {
            return Vec::new();
        };
        if lang_def.tags_query.is_none() {
            return Vec::new();
        }
        let text = buf.rope.to_string();
        let symbols = extract_symbols(&text, lang_def);
        symbols
            .iter()
            .map(|symbol| {
                (
                    format!(
                        "{} [{}]  {}:{}",
                        symbol.name,
                        symbol.kind,
                        symbol.line + 1,
                        symbol.char_col + 1
                    ),
                    symbol.line,
                    symbol.char_col,
                    self.symbol_preview_lines_for_line(symbol.line),
                )
            })
            .collect()
    }

    fn normalize_smart_copy_text(raw: &str) -> String {
        let mut lines: Vec<String> = raw.lines().map(|line| line.to_string()).collect();
        if lines.is_empty() {
            return String::new();
        }

        lines[0] = lines[0].trim_start_matches([' ', '\t']).to_string();

        let min_indent = lines
            .iter()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.chars().take_while(|c| *c == ' ' || *c == '\t').count())
            .min()
            .unwrap_or(0);

        for line in lines.iter_mut().skip(1) {
            if line.trim().is_empty() {
                continue;
            }
            *line = line.chars().skip(min_indent).collect();
        }

        lines.join("\n")
    }

    fn extract_smart_copy_entries(&self) -> Vec<SmartCopyPickerEntry> {
        let buf = self.editor.active_buffer();
        let Some(path) = &buf.file_path else {
            return Vec::new();
        };
        let path_str = path.to_string_lossy();
        let Some(lang_def) = self.editor.language_registry.detect_by_extension(&path_str) else {
            return Vec::new();
        };
        if lang_def.tags_query.is_none() {
            return Vec::new();
        }

        let text = buf.rope.to_string();
        extract_definition_sections(&text, lang_def)
            .into_iter()
            .filter(|section| {
                matches!(
                    section.kind.as_str(),
                    "class" | "function" | "method" | "code_block"
                )
            })
            .filter_map(|section| {
                let raw_copy_text = text.get(section.start_byte..section.end_byte)?;
                let copy_text = Self::normalize_smart_copy_text(raw_copy_text);
                let preview_lines: Vec<String> = copy_text
                    .lines()
                    .take(200)
                    .enumerate()
                    .map(|(idx, line_text)| {
                        format!("{:>5} | {}", section.start_line + idx + 1, line_text)
                    })
                    .collect();

                Some(SmartCopyPickerEntry {
                    label: format!(
                        "{} [{}]  {}:{}",
                        section.name,
                        section.kind,
                        section.line + 1,
                        section.char_col + 1
                    ),
                    line: section.line,
                    char_col: section.char_col,
                    preview_lines,
                    copy_text,
                })
            })
            .collect()
    }

    fn extract_active_doc_lines(&self) -> Vec<String> {
        let doc = self.editor.active_buffer();
        (0..doc.rope.len_lines().min(200))
            .map(|i| {
                doc.rope
                    .line(i)
                    .to_string()
                    .trim_end_matches('\n')
                    .to_string()
            })
            .collect()
    }

    pub fn run(
        &mut self,
        stdout: &mut impl std::io::Write,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.start_home_screen_update_check_if_needed();
        loop {
            let frame_start = Instant::now();
            let frame_deadline = frame_start + FRAME_DURATION_60_FPS;

            // Flush any deferred highlight updates before rendering
            self.editor.update_highlights_if_dirty();

            // Step drag-selection edge auto-scroll while the pointer rests on
            // a pane's top/bottom row (no mouse events arrive without motion).
            self.tick_drag_autoscroll();

            // Update find/replace popup preview if active
            if let Some(popup) = self.compositor.find_replace_popup_mut() {
                let document_rope = &self.editor.active_buffer().rope;
                popup.update_preview(document_rope);
            }

            // Render
            let (term_cols, term_rows) = terminal::size()?;
            let cols = term_cols as usize;
            let rows = term_rows as usize;
            self.last_term_cols = cols;
            self.last_term_rows = rows;
            let default_view_height = if rows > 2 { rows - 2 } else { 1 };
            let default_editor_width = self
                .compositor
                .explorer_layout(cols)
                .map(|(_, _, _, editor_w)| editor_w)
                .unwrap_or(cols);
            let focused_pane = self.compositor.focused_pane_rect(cols, rows);
            let view_height = focused_pane
                .map(|rect| rect.height)
                .unwrap_or(default_view_height);
            let editor_area_width = focused_pane
                .map(|rect| rect.width)
                .unwrap_or(default_editor_width);
            let total_lines = self.editor.active_buffer().rope.len_lines();
            let gutter_w = reserved_left_gutter_width(
                total_lines,
                self.config.show_line_number,
                self.config.line_number_width,
            );
            let text_width = editor_area_width.saturating_sub(gutter_w);
            self.last_text_width = text_width;
            if self.config.wrap {
                self.editor
                    .active_buffer_mut()
                    .ensure_cursor_visible_wrapped(view_height.max(1), text_width);
            } else {
                self.editor
                    .active_buffer_mut()
                    .ensure_cursor_visible_with_horizontal(
                        view_height.max(1),
                        text_width,
                        self.config.horizontal_scroll_margin,
                    );
            }

            let command_display = self.command_display();
            let mut ctx = RenderContext::new_with_chord_display(
                cols,
                rows,
                &self.editor,
                &self.theme,
                &command_display,
                &self.config,
                &self.project_root,
                self.close_confirm,
                self.home_screen_active,
            );
            ctx.home_screen_notice = self.home_screen_update_notice.as_deref();
            if let Some((_ew, _border, editor_x, editor_w)) = self.compositor.explorer_layout(cols)
            {
                ctx.editor_area_x = editor_x;
                ctx.editor_area_width = editor_w;
            }
            self.compositor.render(&ctx, stdout)?;

            // Process events within frame budget
            loop {
                let Some(event) = poll_event_until(frame_deadline)? else {
                    break;
                };
                match event {
                    Event::Key(key_event) => {
                        debug_log!(
                            &self.config,
                            "KeyEvent: code={:?}, modifiers={:?}, kind={:?}",
                            key_event.code,
                            key_event.modifiers,
                            key_event.kind
                        );
                        // Intercept keys when close confirmation is active
                        if self.close_confirm {
                            self.resolve_close_confirmation(key_event);
                            continue;
                        }

                        let snippet_tabstops_active = self.lsp_snippet_session_is_current();
                        let event_result = self.compositor.handle_key_with_snippet_tabstops(
                            key_event,
                            &self.registry,
                            &self.editor.language_registry,
                            &self.config,
                            &self.key_state,
                            snippet_tabstops_active,
                        );

                        match event_result {
                            EventResult::Consumed => {}
                            EventResult::Action(action) => {
                                if self.dispatch_action(action) {
                                    return Ok(());
                                }
                            }
                            EventResult::Ignored => {
                                self.editor.message = None;
                                if self.collect_count_prefix(key_event) {
                                    continue;
                                }
                                if let Some(action) = self.resolve_contextual_key_action(key_event)
                                {
                                    if self.dispatch_action(action) {
                                        return Ok(());
                                    }
                                    continue;
                                }
                                let action = crate::input::keymap::resolve(
                                    key_event,
                                    &mut self.key_state,
                                    &self.editor.mode,
                                    self.editor.macro_recorder.is_recording(),
                                );
                                debug_log!(&self.config, "action: {:?}", action);
                                // Update command helper based on current key_state
                                self.compositor.update_command_helper(
                                    &self.key_state,
                                    self.editor.macro_recorder.registered(),
                                );
                                if self.dispatch_resolved_key_action(action) {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    Event::Resize(_, _) => break, // Resize → re-render immediately
                    Event::Paste(text) => {
                        debug_log!(
                            &self.config,
                            "Paste event: len={} preview={:?}",
                            text.len(),
                            text.chars().take(200).collect::<String>()
                        );
                        // Forward paste to palette if it's open
                        if let Some(palette) = self.compositor.palette_mut() {
                            debug_log!(&self.config, "Paste: forwarding to palette");
                            palette.insert_text(
                                &text,
                                &self.registry,
                                &self.editor.language_registry,
                                &self.config,
                            );
                        } else if let Some(search_bar) = self.compositor.search_bar_mut() {
                            // Forward paste to search bar (for IME input)
                            debug_log!(&self.config, "Paste: forwarding to search_bar");
                            search_bar.insert_text(&text);
                            // Trigger search update with the new input
                            let query = search_bar.input.text.clone();
                            self.dispatch_action(Action::Core(CoreAction::SearchUpdate(query)));
                        } else if self.editor.mode == mode::Mode::Insert {
                            let action = Action::Core(CoreAction::InsertText(text));
                            if self.dispatch_action(action) {
                                return Ok(());
                            }
                        }
                    }
                    Event::Mouse(mouse_event) => {
                        let event_result = self.compositor.handle_mouse(&mouse_event);
                        match event_result {
                            EventResult::Consumed => {}
                            EventResult::Action(action) => {
                                if self.dispatch_action(action) {
                                    return Ok(());
                                }
                            }
                            EventResult::Ignored => match mouse_event.kind {
                                MouseEventKind::ScrollUp => {
                                    self.scroll_active_buffer(-3, view_height, text_width);
                                }
                                MouseEventKind::ScrollDown => {
                                    self.scroll_active_buffer(3, view_height, text_width);
                                }
                                _ => {}
                            },
                        }
                    }
                    _ => {}
                }
            }

            self.emit_plugin_event(PluginEvent::Tick);
            self.poll_plugins();
            self.poll_git_push();
            self.poll_git_runtime();
            self.poll_git_index_runtime();
            self.poll_git_view_diff_runtime();
            self.poll_commit_log_runtime();
            self.poll_file_index_runtime();
            self.poll_update_check_runtime();
            self.poll_appearance_runtime();
        }
    }

    pub fn dispatch_action(&mut self, action: Action) -> bool {
        self.dispatch(action)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Read access to the editor. Primarily a test/integration seam.
    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    /// Mutable access to the editor. Primarily a test/integration seam.
    pub fn editor_mut(&mut self) -> &mut Editor {
        &mut self.editor
    }

    /// Dispatch an action. Returns true if the editor should quit.
    fn dispatch(&mut self, action: Action) -> bool {
        if self.lsp_snippet_session.is_some() && !matches!(&action, Action::Core(_)) {
            self.cancel_lsp_snippet_session();
        }
        let should_quit = match action {
            Action::Core(action) => self.dispatch_core(action),
            Action::Ui(action) => {
                // Closing the palette ends a theme preview; nothing else can
                // dismiss the picker.
                if action == UiAction::ClosePalette {
                    self.restore_theme_from_config();
                }
                self.compositor.apply(action);
                false
            }
            Action::App(action) => self.dispatch_app(action),
            Action::BufferClick {
                buffer_id,
                screen_col,
                screen_row,
            } => {
                self.handle_buffer_click(buffer_id, screen_col, screen_row);
                false
            }
            Action::BufferOpenClick {
                buffer_id,
                screen_col,
                screen_row,
            } => {
                self.handle_buffer_open_click(buffer_id, screen_col, screen_row);
                false
            }
            Action::BufferDrag {
                buffer_id,
                screen_col,
                screen_row,
            } => {
                self.handle_buffer_drag(buffer_id, screen_col, screen_row);
                false
            }
            Action::Noop => false,
        };

        if self.home_screen_active && !self.editor.is_single_clean_scratch() {
            self.materialize_scratch_from_home_if_needed();
        }

        if !should_quit {
            self.sync_focused_window_to_active_buffer();
            self.refresh_markdown_link_hover();
            self.poll_git_index_runtime();
            self.poll_git_view_diff_runtime();
            self.poll_commit_log_runtime();
            self.poll_file_index_runtime();
            self.poll_update_check_runtime();
        }

        should_quit
    }

    fn reload_config_runtime(&mut self) -> Option<String> {
        let config = Config::load();
        self.apply_config_runtime(config)
    }

    fn create_default_config_at_path(&mut self, path: &Path) -> Result<String, String> {
        let merged = if path.exists() {
            let contents = std::fs::read_to_string(path)
                .map_err(|e| format!("Config read failed ({}): {}", path.display(), e))?;
            toml::from_str::<Config>(&contents)
                .map_err(|e| format!("Config parse failed: {}", e))?
        } else {
            Config::default()
        };

        let contents = toml::to_string_pretty(&merged)
            .map_err(|e| format!("Config serialize failed: {}", e))?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Config directory create failed ({}): {}",
                    parent.display(),
                    e
                )
            })?;
        }

        std::fs::write(path, contents)
            .map_err(|e| format!("Config write failed ({}): {}", path.display(), e))?;

        let plugin_error = self.apply_config_runtime(merged);
        let msg = match plugin_error {
            Some(e) => format!(
                "Config written: {} (plugin init failed: {})",
                path.display(),
                e
            ),
            None => format!("Config written: {}", path.display()),
        };
        Ok(msg)
    }

    /// Start or stop the OS appearance poller to match the config. Called at
    /// startup and whenever the config is reloaded, so turning following on
    /// does not need a restart.
    fn sync_appearance_runtime(&mut self) {
        if !self.config.theme.follow_os_appearance {
            // Dropping the handle tells the worker to stop; nothing waits on it.
            self.appearance_runtime = None;
            return;
        }
        if self.appearance_runtime.is_some() {
            return;
        }
        match AppearanceRuntimeHandle::new() {
            Ok(handle) => self.appearance_runtime = Some(handle),
            Err(err) => {
                self.editor.message = Some(format!("OS appearance follow unavailable: {}", err));
            }
        }
    }

    fn poll_appearance_runtime(&mut self) {
        let mut latest = None;
        if let Some(runtime) = &self.appearance_runtime {
            while let Ok(appearance) = runtime.event_rx.try_recv() {
                latest = Some(appearance);
            }
        }
        if let Some(appearance) = latest {
            self.apply_os_appearance(appearance);
        }
    }

    /// Switch to the configured preset for `appearance`. A live theme preview
    /// wins until it ends — the user is looking at the picker.
    fn apply_os_appearance(&mut self, appearance: Appearance) {
        if !self.config.theme.follow_os_appearance || self.theme_preview_active {
            return;
        }
        let preset = if appearance.is_dark() {
            self.config.theme.preset_dark.clone()
        } else {
            self.config.theme.preset_light.clone()
        };
        if self.config.theme.preset == preset {
            return;
        }
        self.config.theme.preset = preset;
        self.theme = Theme::from_config(&self.config.theme);
        self.editor.mark_highlights_dirty();
    }

    /// Apply `preset` for preview only. `[theme] preset` is left alone, so
    /// closing the picker restores whatever the config says.
    fn preview_theme(&mut self, preset: &str) {
        let Some(entry) = crate::syntax::theme::find_preset(preset) else {
            return;
        };
        let mut theme = entry.build();
        theme.apply_config_overrides(&self.config.theme);
        self.theme = theme;
        self.theme_preview_active = true;
        self.editor.mark_highlights_dirty();
    }

    /// Undo a live preview. Deliberately rebuilds from config rather than
    /// restoring a value captured when the preview started.
    fn restore_theme_from_config(&mut self) {
        if !self.theme_preview_active {
            return;
        }
        self.theme = Theme::from_config(&self.config.theme);
        self.theme_preview_active = false;
        self.editor.mark_highlights_dirty();
    }

    fn apply_config_runtime(&mut self, config: Config) -> Option<String> {
        self.pending_lsp_save = None;
        crate::ui::popup_layout::set_popup_percent(
            config.ui.popup_width_percent,
            config.ui.popup_height_percent,
        );
        let theme = Theme::from_config(&config.theme);
        self.config = config;
        self.theme = theme;
        self.git_runtime = Self::build_git_runtime(&self.config).ok();
        self.git_index_runtime = Self::build_git_index_runtime().ok();
        self.git_view_diff_runtime = Self::build_git_view_diff_runtime().ok();
        self.commit_log_runtime = Self::build_commit_log_runtime().ok();
        self.file_index_runtime = Self::build_file_index_runtime().ok();
        self.sync_appearance_runtime();
        self.refresh_file_index_for_current_root();
        self.refresh_git_index_for_current_root();
        let plugin_error = self.rebuild_registry_and_plugin_host();
        self.editor.mark_highlights_dirty();
        self.emit_plugin_event(PluginEvent::BufferActivated {
            doc_id: self.editor.active_buffer().id,
        });
        self.queue_git_status_refresh(true);
        self.queue_active_doc_git_refresh(true);
        plugin_error
    }

    fn record_recent_project_open_for_active_buffer(&self) {
        let active_file = self.editor.active_buffer().file_path.as_deref();
        let _ = self
            .recent_projects
            .record_project_open(&self.project_root, active_file);
    }

    fn record_recent_project_edit_for_active_buffer(&self) {
        let Some(active_file) = self.editor.active_buffer().file_path.as_deref() else {
            return;
        };
        let _ = self
            .recent_projects
            .record_file_edit(&self.project_root, active_file);
    }

    fn emit_plugin_event(&mut self, event: PluginEvent) {
        let cancel_pending_save =
            self.pending_lsp_save
                .as_ref()
                .is_some_and(|pending| match &event {
                    PluginEvent::BufferChanged { doc_id }
                    | PluginEvent::BufferPathChanged { doc_id, .. }
                    | PluginEvent::BufferClosed { doc_id, .. } => *doc_id == pending.document_id,
                    PluginEvent::BufferActivated { doc_id } => *doc_id != pending.document_id,
                    _ => false,
                });
        if cancel_pending_save {
            self.pending_lsp_save = None;
            self.editor.message = Some(
                "Canceled stale format-on-save; the buffer was not written (save again)"
                    .to_string(),
            );
        }
        let stale_inlay_doc = match &event {
            PluginEvent::BufferChanged { doc_id }
            | PluginEvent::BufferPathChanged { doc_id, .. } => Some(*doc_id),
            _ => None,
        };
        if let Some(doc_id) = stale_inlay_doc
            && let Some(document) = self.editor.buffer_by_id_mut(doc_id)
        {
            document.lsp_inlay_hints.clear();
            document.lsp_document_highlights.clear();
        }
        if matches!(
            event,
            PluginEvent::BufferActivated { .. }
                | PluginEvent::BufferPathChanged { .. }
                | PluginEvent::BufferClosed { .. }
        ) {
            self.compositor.close_lsp_documentation();
        } else if matches!(event, PluginEvent::BufferChanged { .. }) {
            // Hover describes the position before the edit and is immediately
            // stale. Signature help, however, should remain visible while the
            // user types arguments and only closes when the call is ended.
            self.compositor.close_lsp_hover();
            let document = self.editor.active_buffer();
            if document
                .cursor()
                .checked_sub(1)
                .is_some_and(|index| document.rope.char(index) == ')')
            {
                self.compositor.close_lsp_signature_help();
            }
        }
        if matches!(event, PluginEvent::BufferActivated { .. }) {
            self.record_recent_project_open_for_active_buffer();
        }
        if let PluginEvent::BufferSaved { doc_id } = &event {
            self.update_symbol_index_for_saved_doc(*doc_id);
        }
        let ctx = PluginContext::new(&self.editor, &self.project_root, &self.config);
        let outputs = self.plugin_host.on_event(&event, &ctx);
        self.apply_plugin_outputs(outputs);
    }

    fn poll_plugins(&mut self) {
        let ctx = PluginContext::new(&self.editor, &self.project_root, &self.config);
        let outputs = self.plugin_host.poll(&ctx);
        self.apply_plugin_outputs(outputs);
    }

    fn active_document_matches_lsp_response(&self, uri: &str, generation: u64) -> bool {
        let document = self.editor.active_buffer();
        document.version == generation
            && document
                .file_path
                .as_deref()
                .and_then(crate::command::lsp::path_to_file_uri)
                .as_deref()
                == Some(uri)
    }

    fn active_document_matches_lsp_completion(&self, context: &LspCompletionContext) -> bool {
        self.active_document_matches_lsp_response(&context.uri, context.generation)
            && self.editor.active_buffer().cursor_position_utf16()
                == (context.line, context.character_utf16)
    }

    fn apply_plugin_outputs(&mut self, outputs: Vec<PluginOutput>) {
        for output in outputs {
            match output {
                PluginOutput::Message(msg) => {
                    self.editor.message = Some(msg);
                }
                PluginOutput::OpenUrl(url) => {
                    self.open_url_in_browser(&url);
                }
                PluginOutput::OpenFileAtLsp {
                    path,
                    line,
                    character_utf16,
                } => {
                    self.open_file_at_lsp_location(&path, line, character_utf16);
                }
                PluginOutput::OpenLspReferencesPicker {
                    caller_label,
                    locations,
                } => {
                    self.open_lsp_references_picker(caller_label, locations);
                }
                PluginOutput::OpenLspSymbolPicker {
                    caller_label,
                    entries,
                } => {
                    self.open_lsp_symbol_picker(caller_label, entries);
                }
                PluginOutput::OpenLspDiagnosticsPicker {
                    caller_label,
                    diagnostics,
                } => {
                    self.open_lsp_diagnostics_picker(caller_label, diagnostics);
                }
                PluginOutput::SetDiagnostics {
                    path,
                    version,
                    diagnostics,
                } => {
                    self.editor
                        .set_lsp_diagnostics_for_path(&path, version, diagnostics);
                }
                PluginOutput::ClearDiagnostics { path } => {
                    self.editor.clear_lsp_diagnostics_for_path(&path);
                }
                PluginOutput::ShowLspCompletions { context, items } => {
                    if self.active_document_matches_lsp_completion(&context) {
                        self.compositor.set_lsp_completion_items(context, items);
                        if let Some((context, item)) =
                            self.compositor.selected_lsp_completion_resolve_request()
                        {
                            self.emit_plugin_event(PluginEvent::LspCompletionResolveRequested {
                                context,
                                item,
                                accept_after_resolve: false,
                            });
                        }
                    }
                }
                PluginOutput::ApplyResolvedLspCompletion { context, item } => {
                    if self.active_document_matches_lsp_completion(&context) {
                        self.emit_plugin_event(PluginEvent::LspCompletionClosed {
                            context: context.clone(),
                        });
                        self.apply_lsp_completion_item(&item);
                    } else {
                        self.compositor.close_lsp_completion();
                        self.editor.message =
                            Some("Discarded stale resolved LSP completion".to_string());
                    }
                }
                PluginOutput::CloseLspCompletion => {
                    self.compositor.close_lsp_completion();
                }
                PluginOutput::ShowLspHover {
                    uri,
                    generation,
                    contents,
                } => {
                    if self.active_document_matches_lsp_response(&uri, generation) {
                        self.compositor.show_lsp_hover(contents);
                    }
                }
                PluginOutput::ShowLspSignatureHelp {
                    uri,
                    generation,
                    signature_help,
                } => {
                    if self.active_document_matches_lsp_response(&uri, generation) {
                        self.compositor.show_lsp_signature_help(signature_help);
                    }
                }
                PluginOutput::SetLspInlayHints {
                    uri,
                    generation,
                    hints,
                } => {
                    if self.active_document_matches_lsp_response(&uri, generation) {
                        self.editor.active_buffer_mut().lsp_inlay_hints = hints;
                    }
                }
                PluginOutput::ClearLspInlayHints { uri } => {
                    if let Some(path) = crate::command::lsp::file_uri_to_path(&uri)
                        && let Some(document) = self.editor.buffer_by_path_mut(&path)
                    {
                        document.lsp_inlay_hints.clear();
                    }
                }
                PluginOutput::SetLspDocumentHighlights {
                    context,
                    highlights,
                } => {
                    if let Some(uri) = context.uri.as_deref()
                        && self.active_document_matches_lsp_response(uri, context.generation)
                        && self.editor.active_buffer().cursor_position_utf16()
                            == (
                                context.line.unwrap_or(u32::MAX),
                                context.character_utf16.unwrap_or(u32::MAX),
                            )
                    {
                        self.editor.active_buffer_mut().lsp_document_highlights = highlights;
                    }
                }
                PluginOutput::ClearLspDocumentHighlights { uri } => {
                    if let Some(path) = crate::command::lsp::file_uri_to_path(&uri)
                        && let Some(document) = self.editor.buffer_by_path_mut(&path)
                    {
                        document.lsp_document_highlights.clear();
                    }
                }
                PluginOutput::SetLspDocumentColors {
                    uri,
                    generation,
                    colors,
                } => {
                    if let Some(path) = crate::command::lsp::file_uri_to_path(&uri)
                        && let Some(document) = self.editor.buffer_by_path_mut(&path)
                        && document.version == generation
                    {
                        document.lsp_document_colors = colors;
                    }
                }
                PluginOutput::ClearLspDocumentColors { uri } => {
                    if let Some(path) = crate::command::lsp::file_uri_to_path(&uri)
                        && let Some(document) = self.editor.buffer_by_path_mut(&path)
                    {
                        document.lsp_document_colors.clear();
                    }
                }
                PluginOutput::ApplyLspWorkspaceEdit { edit, label } => {
                    if let Err(error) = self.apply_lsp_workspace_edit(&edit) {
                        self.editor.message = Some(format!("{label} failed: {error}"));
                    } else {
                        self.editor.message = Some(format!("{label} applied"));
                    }
                }
                PluginOutput::FinishLspFormatBeforeSave {
                    context,
                    edit,
                    error,
                } => self.finish_lsp_format_before_save(context, edit, error),
                PluginOutput::PromptLspRename(prompt) => {
                    if let Some(uri) = prompt.context.uri.as_deref()
                        && self.active_document_matches_lsp_response(uri, prompt.context.generation)
                    {
                        self.compositor.show_lsp_rename(prompt);
                    }
                }
                PluginOutput::ShowLspCodeActions(actions) => {
                    let current = actions.first().is_some_and(|selection| {
                        selection.context.uri.as_deref().is_some_and(|uri| {
                            self.active_document_matches_lsp_response(
                                uri,
                                selection.context.generation,
                            )
                        })
                    });
                    if current {
                        self.compositor.show_lsp_code_actions(actions);
                    }
                }
                PluginOutput::ShowLspDocumentLinks(links) => {
                    let current = links.first().is_some_and(|selection| {
                        selection.context.uri.as_deref().is_some_and(|uri| {
                            self.active_document_matches_lsp_response(
                                uri,
                                selection.context.generation,
                            )
                        })
                    });
                    if current {
                        self.compositor.show_lsp_document_links(links);
                    }
                }
                PluginOutput::ApplyLspCodeAction(selection) => {
                    let current = selection.context.uri.as_deref().is_some_and(|uri| {
                        self.active_document_matches_lsp_response(uri, selection.context.generation)
                    });
                    if !current {
                        self.editor.message = Some("Discarded stale LSP code action".to_string());
                        continue;
                    }
                    if let Some(edit) = selection.action.edit.as_ref()
                        && let Err(error) = self.apply_lsp_workspace_edit(edit)
                    {
                        self.editor.message = Some(format!(
                            "Code action '{}' failed: {error}",
                            selection.action.title
                        ));
                        continue;
                    }
                    if let Some(command) = selection.action.command {
                        let document = self.editor.active_buffer();
                        let context = selection
                            .context
                            .uri
                            .as_deref()
                            .map(|uri| {
                                crate::core::lsp_types::LspRequestContext::document(
                                    uri,
                                    document.version,
                                )
                            })
                            .unwrap_or(selection.context);
                        self.emit_plugin_event(PluginEvent::LspExecuteCommand {
                            server: selection.server,
                            context,
                            command,
                            origin: crate::core::lsp_types::LspCommandOrigin::CodeAction,
                        });
                    } else {
                        self.editor.message =
                            Some(format!("Code action '{}' applied", selection.action.title));
                    }
                }
                PluginOutput::LspGotoDefinitionUnavailable => {
                    self.goto_definition_via_symbol_index();
                }
            }
        }

        if self.home_screen_active && !self.editor.is_single_clean_scratch() {
            self.materialize_scratch_from_home_if_needed();
        }
    }

    fn open_url_in_browser(&mut self, url: &str) {
        if let Err(err) = spawn_open_url(url) {
            self.editor.message = Some(format!("Failed to open URL: {err}"));
        }
    }

    fn is_active_in_editor_diff_buffer(&self) -> bool {
        self.in_editor_diff_buffers
            .contains_key(&self.editor.active_buffer().id)
    }

    fn is_active_git_commit_buffer(&self) -> bool {
        self.git_commit_buffers
            .contains_key(&self.editor.active_buffer().id)
    }

    fn apply_in_editor_diff_view_to_active_buffer(&mut self, view: InEditorDiffView) {
        let active_id = self.editor.active_buffer().id;
        {
            let doc = self.editor.active_buffer_mut();
            doc.rope = ropey::Rope::from_str(&view.text);
            doc.cursors = vec![0];
            doc.scroll_offset = 0;
            doc.horizontal_scroll_offset = 0;
            doc.selections = vec![None];
            doc.dirty = false;
            doc.pending_edits.clear();
            doc.history = crate::core::history::History::new();
            doc.git_gutter.clear();
        }
        self.in_editor_diff_buffers.insert(
            active_id,
            InEditorDiffBufferState {
                line_targets: view.line_targets,
            },
        );
        self.editor.register_highlights_for_extension("diff");
        self.editor.mark_highlights_dirty();
    }

    fn open_search_results_scratch(
        &mut self,
        query: &str,
        entries: &[crate::input::action::SearchResultEntry],
    ) {
        let previous_buffer_id = self.editor.active_buffer().id;
        if self.editor.active_buffer().file_path.is_some() {
            self.editor.new_buffer();
        }
        self.materialize_scratch_from_home_if_needed();

        let mut text = String::new();
        text.push_str(&format!(
            "Global search: {:?}  ({} matches)\n\n",
            query,
            entries.len()
        ));
        let header_lines = text.lines().count();
        let mut line_targets: HashMap<usize, SearchResultsJumpTarget> = HashMap::new();
        for (i, entry) in entries.iter().enumerate() {
            text.push_str(&format!(
                "{}:{}:{}: {}\n",
                entry.rel_path,
                entry.line + 1,
                entry.char_col + 1,
                entry.excerpt,
            ));
            line_targets.insert(
                header_lines + i,
                SearchResultsJumpTarget {
                    path: self.project_root.join(&entry.rel_path),
                    line: entry.line,
                    char_col: entry.char_col,
                },
            );
        }

        {
            let doc = self.editor.active_buffer_mut();
            doc.rope = ropey::Rope::from_str(&text);
            doc.cursors = vec![0];
            doc.scroll_offset = 0;
            doc.horizontal_scroll_offset = 0;
            doc.selections = vec![None];
            doc.dirty = false;
            doc.pending_edits.clear();
            doc.history = crate::core::history::History::new();
            doc.git_gutter.clear();
        }
        let active_id = self.editor.active_buffer().id;
        self.search_results_buffers
            .insert(active_id, SearchResultsBufferState { line_targets });
        self.editor.mark_highlights_dirty();
        if active_id != previous_buffer_id {
            self.emit_plugin_event(PluginEvent::BufferActivated { doc_id: active_id });
        } else {
            self.emit_plugin_event(PluginEvent::BufferChanged { doc_id: active_id });
        }
        self.editor.message = Some(format!("Search results for {:?} sent to buffer", query));
    }

    fn is_active_search_results_buffer(&self) -> bool {
        self.search_results_buffers
            .contains_key(&self.editor.active_buffer().id)
    }

    fn open_search_results_target_under_cursor(&mut self) -> bool {
        let buffer_id = self.editor.active_buffer().id;
        let cursor_line = self.editor.active_buffer().cursor_line();
        let target = self
            .search_results_buffers
            .get(&buffer_id)
            .and_then(|state| state.line_targets.get(&cursor_line))
            .cloned();
        let Some(target) = target else {
            return false;
        };
        self.open_file_at_char_location(&target.path, target.line, target.char_col);
        true
    }

    fn prune_search_results_buffers(&mut self) {
        self.search_results_buffers
            .retain(|buffer_id, _| self.editor.buffer_by_id(*buffer_id).is_some());
    }

    fn open_in_editor_diff_view(&mut self) -> Result<(), String> {
        let view = build_in_editor_diff_view(&self.project_root)?;
        let previous_buffer_id = self.editor.active_buffer().id;
        if self.editor.active_buffer().file_path.is_some() {
            self.editor.new_buffer();
        }
        self.materialize_scratch_from_home_if_needed();
        self.apply_in_editor_diff_view_to_active_buffer(view);
        if self.editor.active_buffer().id != previous_buffer_id {
            self.emit_plugin_event(PluginEvent::BufferActivated {
                doc_id: self.editor.active_buffer().id,
            });
        } else {
            self.emit_plugin_event(PluginEvent::BufferChanged {
                doc_id: self.editor.active_buffer().id,
            });
        }
        Ok(())
    }

    fn refresh_active_in_editor_diff_view(&mut self) -> Result<bool, String> {
        if !self.is_active_in_editor_diff_buffer() {
            return Ok(false);
        }
        let view = build_in_editor_diff_view(&self.project_root)?;
        self.apply_in_editor_diff_view_to_active_buffer(view);
        self.emit_plugin_event(PluginEvent::BufferChanged {
            doc_id: self.editor.active_buffer().id,
        });
        Ok(true)
    }

    fn open_git_commit_message_buffer(&mut self) -> Result<(), String> {
        let repo_root = self.active_buffer_repo_root();
        if !crate::command::git::git_has_staged_changes_in(&repo_root)? {
            return Err("No staged changes to commit".to_string());
        }
        let commit_editmsg_path = crate::command::git::git_commit_editmsg_path_in(&repo_root)?;
        crate::command::git::git_prepare_commit_editmsg_template_in(
            &repo_root,
            &commit_editmsg_path,
        )?;
        let path_str = commit_editmsg_path.to_string_lossy().to_string();
        self.flush_insert_transaction_if_active();
        self.editor.open_file(&path_str);
        let _ = self.editor.reload_active_buffer_from_disk();
        self.editor.active_buffer_mut().set_cursor_line_char(0, 0);
        let active_id = self.editor.active_buffer().id;
        self.git_commit_buffers.insert(
            active_id,
            GitCommitBufferState {
                project_root: repo_root,
                commit_editmsg_path,
            },
        );
        self.emit_plugin_event(PluginEvent::BufferActivated { doc_id: active_id });
        Ok(())
    }

    fn open_git_branch_picker(&mut self) -> Result<(), String> {
        self.ensure_git_index_started_if_needed();
        let repo_root = self.active_buffer_repo_root();
        let entries = self.git_branch_picker_entries_for_root(&repo_root);
        if entries.is_empty() {
            if self.git_index_loading_for_root(&repo_root)
                || (self.git_index_matches_root(&repo_root)
                    && !self.git_index_snapshot.branches_ready)
            {
                let palette = Palette::new_git_branch_picker(Vec::new());
                self.push_palette(palette);
                self.editor.message = Some("Indexing git branches...".to_string());
                return Ok(());
            }
            return Err("No local branches found".to_string());
        }
        let palette = Palette::new_git_branch_picker(entries);
        self.push_palette(palette);
        Ok(())
    }

    fn open_git_branch_compare_picker(&mut self) -> Result<(), String> {
        self.ensure_git_index_started_if_needed();
        let repo_root = self.active_buffer_repo_root();
        let entries = self.reorder_by_recent_compare_bases(
            &repo_root,
            self.git_branch_picker_entries_for_root(&repo_root),
        );
        if entries.is_empty() {
            if self.git_index_loading_for_root(&repo_root)
                || (self.git_index_matches_root(&repo_root)
                    && !self.git_index_snapshot.branches_ready)
            {
                let palette = Palette::new_git_branch_compare_picker(Vec::new());
                self.push_palette(palette);
                self.editor.message = Some("Indexing git branches...".to_string());
                return Ok(());
            }
            return Err("No local branches found".to_string());
        }
        let palette = Palette::new_git_branch_compare_picker(entries);
        self.push_palette(palette);
        Ok(())
    }

    fn open_git_branch_compare_sidebar_picker(&mut self) -> Result<(), String> {
        self.ensure_git_index_started_if_needed();
        let repo_root = self.active_buffer_repo_root();
        let entries = self.reorder_by_recent_compare_bases(
            &repo_root,
            self.git_branch_picker_entries_for_root(&repo_root),
        );
        if entries.is_empty() {
            if self.git_index_loading_for_root(&repo_root)
                || (self.git_index_matches_root(&repo_root)
                    && !self.git_index_snapshot.branches_ready)
            {
                let palette = Palette::new_git_branch_compare_sidebar_picker(Vec::new());
                self.push_palette(palette);
                self.editor.message = Some("Indexing git branches...".to_string());
                return Ok(());
            }
            return Err("No local branches found".to_string());
        }
        let palette = Palette::new_git_branch_compare_sidebar_picker(entries);
        self.push_palette(palette);
        Ok(())
    }

    /// The shared viewed-checkbox store, opened on first use.
    pub(crate) fn diff_viewed_store(&mut self) -> &crate::command::diff_viewed::ViewedStore {
        self.diff_viewed_store
            .get_or_insert_with(crate::command::diff_viewed::ViewedStore::open)
    }

    pub(crate) fn open_branch_compare_file_diff_view(
        &mut self,
        repo_root: &Path,
        base: &str,
        path: &str,
    ) -> Result<(), String> {
        let view = crate::command::in_editor_diff::build_branch_compare_file_diff_view(
            repo_root, base, path,
        )?;
        let previous_buffer_id = self.editor.active_buffer().id;
        if self.editor.active_buffer().file_path.is_some() {
            self.editor.new_buffer();
        }
        self.materialize_scratch_from_home_if_needed();
        self.apply_in_editor_diff_view_to_active_buffer(view);
        if self.editor.active_buffer().id != previous_buffer_id {
            self.emit_plugin_event(PluginEvent::BufferActivated {
                doc_id: self.editor.active_buffer().id,
            });
        } else {
            self.emit_plugin_event(PluginEvent::BufferChanged {
                doc_id: self.editor.active_buffer().id,
            });
        }
        Ok(())
    }

    fn open_branch_compare_view(&mut self, other_branch: &str) -> Result<(), String> {
        let repo_root = self.active_buffer_repo_root();
        let view = crate::command::in_editor_diff::build_branch_compare_diff_view(
            &repo_root,
            other_branch,
        )?;
        let previous_buffer_id = self.editor.active_buffer().id;
        if self.editor.active_buffer().file_path.is_some() {
            self.editor.new_buffer();
        }
        self.materialize_scratch_from_home_if_needed();
        self.apply_in_editor_diff_view_to_active_buffer(view);
        if self.editor.active_buffer().id != previous_buffer_id {
            self.emit_plugin_event(PluginEvent::BufferActivated {
                doc_id: self.editor.active_buffer().id,
            });
        } else {
            self.emit_plugin_event(PluginEvent::BufferChanged {
                doc_id: self.editor.active_buffer().id,
            });
        }
        Ok(())
    }

    fn open_commit_diff_view(&mut self, hash: &str) -> Result<(), String> {
        let view =
            crate::command::in_editor_diff::build_commit_diff_view(&self.project_root, hash)?;
        let previous_buffer_id = self.editor.active_buffer().id;
        if self.editor.active_buffer().file_path.is_some() {
            self.editor.new_buffer();
        }
        self.materialize_scratch_from_home_if_needed();
        self.apply_in_editor_diff_view_to_active_buffer(view);
        if self.editor.active_buffer().id != previous_buffer_id {
            self.emit_plugin_event(PluginEvent::BufferActivated {
                doc_id: self.editor.active_buffer().id,
            });
        } else {
            self.emit_plugin_event(PluginEvent::BufferChanged {
                doc_id: self.editor.active_buffer().id,
            });
        }
        Ok(())
    }

    fn open_file_at_char_location(&mut self, path: &Path, line: usize, char_col: usize) {
        self.flush_insert_transaction_if_active();
        let jump_before = self.editor.current_jump_location();
        let path_str = path.to_string_lossy().to_string();
        self.editor.open_file(&path_str);
        self.editor
            .active_buffer_mut()
            .set_cursor_line_char(line, char_col);
        let jump_after = self.editor.current_jump_location();
        self.record_jump_transition_if_needed(jump_before, jump_after);
        self.emit_plugin_event(PluginEvent::BufferActivated {
            doc_id: self.editor.active_buffer().id,
        });
        self.queue_active_doc_git_refresh(true);
    }

    fn open_in_editor_diff_target_under_cursor(&mut self) -> bool {
        let buffer_id = self.editor.active_buffer().id;
        let cursor_line = self.editor.active_buffer().cursor_line();
        let target = self
            .in_editor_diff_buffers
            .get(&buffer_id)
            .and_then(|state| state.line_targets.get(&cursor_line))
            .cloned();
        let Some(target) = target else {
            return false;
        };
        self.open_file_at_char_location(&target.path, target.line, target.char_col);
        true
    }

    fn open_file_at_lsp_location(&mut self, path: &Path, line: usize, character_utf16: usize) {
        self.flush_insert_transaction_if_active();
        let jump_before = self.editor.current_jump_location();
        let path_str = path.to_string_lossy().to_string();
        self.editor.open_file(&path_str);
        let char_col = self
            .editor
            .active_buffer()
            .utf16_to_char_col(line, character_utf16);
        self.editor
            .active_buffer_mut()
            .set_cursor_line_char(line, char_col);
        let jump_after = self.editor.current_jump_location();
        self.record_jump_transition_if_needed(jump_before, jump_after);
        self.emit_plugin_event(PluginEvent::BufferActivated {
            doc_id: self.editor.active_buffer().id,
        });
        self.queue_active_doc_git_refresh(true);
    }

    /// Determine which directory to open the explorer in.
    /// Priority: saved state > active buffer's parent > project_root
    fn resolve_explorer_open_target(&self) -> (PathBuf, Option<String>) {
        if let Some(ref dir) = self.last_explorer_dir {
            return (dir.clone(), self.last_explorer_selected.clone());
        }
        if let Some(ref fp) = self.editor.active_buffer().file_path
            && let Some(parent) = fp.parent()
        {
            let name = fp.file_name().map(|n| n.to_string_lossy().to_string());
            return (parent.to_path_buf(), name);
        }
        (self.project_root.clone(), None)
    }

    /// Determine which directory to reveal the current file in.
    /// Always uses active buffer's parent or falls back to project_root.
    fn resolve_reveal_target(&self) -> (PathBuf, Option<String>) {
        if let Some(ref fp) = self.editor.active_buffer().file_path
            && let Some(parent) = fp.parent()
        {
            let name = fp.file_name().map(|n| n.to_string_lossy().to_string());
            return (parent.to_path_buf(), name);
        }
        (self.project_root.clone(), None)
    }

    fn resolve_selected_project_root(&self, selected: &Path) -> Result<PathBuf, String> {
        let selected_abs = if selected.is_absolute() {
            selected.to_path_buf()
        } else {
            self.project_root.join(selected)
        };

        let candidate = if selected_abs.is_dir() {
            selected_abs
        } else if selected_abs.is_file() {
            selected_abs
                .parent()
                .map(|p| p.to_path_buf())
                .ok_or_else(|| "selected file has no parent directory".to_string())?
        } else {
            return Err(format!(
                "path does not exist: {}",
                selected_abs.to_string_lossy()
            ));
        };

        if !candidate.is_dir() {
            return Err(format!(
                "selected path is not a directory: {}",
                candidate.to_string_lossy()
            ));
        }

        Ok(std::fs::canonicalize(&candidate).unwrap_or(candidate))
    }

    fn apply_project_root_change(&mut self, new_root: PathBuf) {
        self.compositor.apply(UiAction::CloseProjectRootPopup);
        self.compositor.apply(UiAction::CloseRecentProjectPopup);
        self.compositor.apply(UiAction::CloseExplorerPopup);
        self.compositor.close_explorer();
        self.last_explorer_dir = None;
        self.last_explorer_selected = None;
        // The stashed sidebar belonged to the old project; drop it.
        self.stashed_explorer = None;

        if self.project_root == new_root {
            self.editor.message = Some(format!(
                "Project root unchanged: {}",
                self.project_root.display()
            ));
            return;
        }

        // Rebuilding the plugin host invalidates the formatter that owns an
        // intercepted save. A late output from the old host must not write.
        self.pending_lsp_save = None;
        self.project_root = new_root;
        self.discovered_repos = crate::project::discover_sub_repos(&self.project_root);
        self.git_multi_index_snapshots.clear();
        self.command_history = Rc::new(CommandHistory::new(&self.project_root));
        self.refresh_file_index_for_current_root();
        self.refresh_git_index_for_current_root();
        self.git_status_cache.clear();

        let plugin_error = self.rebuild_registry_and_plugin_host();
        self.emit_plugin_event(PluginEvent::BufferActivated {
            doc_id: self.editor.active_buffer().id,
        });

        self.editor.message = Some(match plugin_error {
            Some(err) => format!(
                "Project root changed to {} (plugin init failed: {})",
                self.project_root.display(),
                err
            ),
            None => format!("Project root changed to {}", self.project_root.display()),
        });
    }

    fn fetch_pr_list(
        project_root: &std::path::Path,
    ) -> Result<Vec<crate::ui::overlays::github::pr_picker::PrEntry>, String> {
        let output = std::process::Command::new("gh")
            .args([
                "pr",
                "list",
                "--json",
                "number,title,body,url,state,author,headRefName,createdAt,labels",
                "--limit",
                "100",
            ])
            .current_dir(project_root)
            .output()
            .map_err(|e| format!("Failed to run gh: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!("gh error: {}", stderr));
        }

        let json = String::from_utf8_lossy(&output.stdout);
        crate::ui::overlays::github::pr_picker::parse_gh_pr_json(&json)
    }

    fn fetch_issue_list(
        project_root: &std::path::Path,
    ) -> Result<Vec<crate::ui::overlays::github::issue_picker::IssueEntry>, String> {
        let output = std::process::Command::new("gh")
            .args([
                "issue",
                "list",
                "--state",
                "open",
                "--json",
                "number,title,body,url,state,author,createdAt,labels,comments",
                "--limit",
                "100",
            ])
            .current_dir(project_root)
            .output()
            .map_err(|e| format!("Failed to run gh: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!("gh error: {}", stderr));
        }

        let json = String::from_utf8_lossy(&output.stdout);
        crate::ui::overlays::github::issue_picker::parse_gh_issue_json(&json)
    }
}

fn lsp_range_to_char_range(document: &Document, range: LspRange) -> Option<(usize, usize)> {
    fn position_to_char(document: &Document, line: usize, character_utf16: usize) -> Option<usize> {
        if line >= document.rope.len_lines() {
            return None;
        }
        let line_start = document.rope.line_to_char(line);
        Some(line_start + document.utf16_to_char_col(line, character_utf16))
    }

    let start = position_to_char(document, range.start.line, range.start.character_utf16)?;
    let end = position_to_char(document, range.end.line, range.end.character_utf16)?;
    (start <= end).then_some((start, end))
}

fn strict_lsp_range_to_char_range(document: &Document, range: LspRange) -> Option<(usize, usize)> {
    fn position_to_char(document: &Document, line: usize, character_utf16: usize) -> Option<usize> {
        if line >= document.rope.len_lines() {
            return None;
        }
        let line_start = document.rope.line_to_char(line);
        let line_text = document.rope.line(line).to_string();
        let line_text = line_text.strip_suffix('\n').unwrap_or(&line_text);
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        let mut units = 0usize;
        let mut chars = 0usize;
        if character_utf16 == 0 {
            return Some(line_start);
        }
        for character in line_text.chars() {
            units += character.len_utf16();
            chars += 1;
            if units == character_utf16 {
                return Some(line_start + chars);
            }
            if units > character_utf16 {
                return None;
            }
        }
        (units == character_utf16).then_some(line_start + chars)
    }

    let start = position_to_char(document, range.start.line, range.start.character_utf16)?;
    let end = position_to_char(document, range.end.line, range.end.character_utf16)?;
    (start <= end).then_some((start, end))
}

fn lsp_text_edits_overlap(edits: &[PreparedLspTextEdit]) -> bool {
    edits.iter().enumerate().any(|(index, left)| {
        edits[index + 1..].iter().any(|right| {
            if left.start == left.end && right.start == right.end {
                left.start == right.start
            } else if left.start == left.end {
                left.start > right.start && left.start < right.end
            } else if right.start == right.end {
                right.start > left.start && right.start < left.end
            } else {
                left.start < right.end && right.start < left.end
            }
        })
    })
}

fn normalized_lsp_edit_path(path: &Path) -> Option<PathBuf> {
    crate::command::lsp::path_to_file_uri(path)
        .as_deref()
        .and_then(crate::command::lsp::file_uri_to_path)
}

fn prepare_lsp_workspace_edit(
    editor: &Editor,
    project_root: &Path,
    edit: &crate::core::lsp_types::LspWorkspaceEdit,
) -> Result<Vec<PreparedLspDocumentEdits>, String> {
    use crate::core::lsp_types::LspDocumentChange;

    let root = normalized_lsp_edit_path(project_root)
        .ok_or_else(|| "workspace root cannot be normalized".to_string())?;
    let mut targets = HashSet::new();
    let mut prepared = Vec::new();

    for change in &edit.document_changes {
        let text_document_edit = match change {
            LspDocumentChange::TextDocumentEdit(edit) => edit,
            LspDocumentChange::CreateFile { uri } => {
                return Err(format!("resource create is not supported: {uri}"));
            }
            LspDocumentChange::RenameFile { old_uri, new_uri } => {
                return Err(format!(
                    "resource rename is not supported: {old_uri} -> {new_uri}"
                ));
            }
            LspDocumentChange::DeleteFile { uri } => {
                return Err(format!("resource delete is not supported: {uri}"));
            }
        };
        let uri = &text_document_edit.text_document.uri;
        let raw_path = crate::command::lsp::file_uri_to_path(uri)
            .ok_or_else(|| format!("workspace edit URI is not a local file: {uri}"))?;
        let path = normalized_lsp_edit_path(&raw_path)
            .ok_or_else(|| format!("workspace edit path cannot be normalized: {uri}"))?;
        if !path.starts_with(&root) {
            return Err(format!(
                "workspace edit target is outside the workspace: {}",
                path.display()
            ));
        }
        if !targets.insert(path.clone()) {
            return Err(format!(
                "workspace edit contains duplicate document changes: {}",
                path.display()
            ));
        }

        let existing = editor.buffer_by_path(&path);
        if existing.is_none() && !path.is_file() {
            return Err(format!(
                "workspace edit target is not an open or existing file: {}",
                path.display()
            ));
        }
        if let Some(version) = text_document_edit.text_document.version {
            let Some(expected_generation) = text_document_edit.text_document.editor_generation
            else {
                return Err(format!(
                    "versioned workspace edit cannot be safely validated for {} (wire version {version}); refusing to apply",
                    path.display()
                ));
            };
            let Some(document) = existing else {
                return Err(format!(
                    "versioned workspace edit targets an unopened document: {}",
                    path.display()
                ));
            };
            if document.version != expected_generation {
                return Err(format!(
                    "versioned workspace edit is stale for {} (expected editor generation {expected_generation}, current {})",
                    path.display(),
                    document.version
                ));
            }
        }

        let temporary;
        let document = if let Some(document) = existing {
            document
        } else {
            temporary = Document::from_file(0, &path.to_string_lossy());
            &temporary
        };
        let mut edits = text_document_edit
            .edits
            .iter()
            .map(|edit| {
                let (start, end) = strict_lsp_range_to_char_range(document, edit.range)
                    .ok_or_else(|| {
                        format!("workspace edit contains an invalid UTF-16 range for {uri}")
                    })?;
                Ok(PreparedLspTextEdit {
                    start,
                    end,
                    new_text: edit.new_text.clone(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if lsp_text_edits_overlap(&edits) {
            return Err(format!(
                "workspace edit contains overlapping edits for {}",
                path.display()
            ));
        }
        edits.sort_by(|left, right| {
            right
                .start
                .cmp(&left.start)
                .then_with(|| right.end.cmp(&left.end))
        });
        prepared.push(PreparedLspDocumentEdits {
            path,
            document_id: existing.map(|document| document.id),
            edits,
        });
    }
    Ok(prepared)
}

fn apply_lsp_workspace_edit_to_editor(
    editor: &mut Editor,
    project_root: &Path,
    edit: &crate::core::lsp_types::LspWorkspaceEdit,
) -> Result<Vec<usize>, String> {
    let prepared = prepare_lsp_workspace_edit(editor, project_root, edit)?;
    let mut changed = Vec::new();
    for document_edits in prepared {
        let doc_id = document_edits
            .document_id
            .unwrap_or_else(|| editor.ensure_file_buffer(&document_edits.path));
        let document = editor
            .buffer_by_id_mut(doc_id)
            .ok_or_else(|| format!("workspace edit buffer disappeared: {doc_id}"))?;
        document.flush_transaction();
        document.begin_transaction();
        let mut did_edit = false;
        for edit in document_edits.edits {
            if edit.start == edit.end && edit.new_text.is_empty() {
                continue;
            }
            if edit.start < edit.end {
                document.delete_range(edit.start, edit.end);
            }
            if !edit.new_text.is_empty() {
                document.insert_text_at(edit.start, &edit.new_text);
            }
            did_edit = true;
        }
        let cursors_after = document.cursors.clone();
        document.history.update_cursors_after(&cursors_after);
        document.commit_transaction();
        if did_edit {
            changed.push(doc_id);
        }
    }
    Ok(changed)
}

fn lsp_completion_edits_overlap(edits: &[PreparedLspCompletionEdit]) -> bool {
    for (index, left) in edits.iter().enumerate() {
        for right in &edits[index + 1..] {
            let overlap = if left.start == left.end && right.start == right.end {
                left.start == right.start
            } else if left.start == left.end {
                left.start > right.start && left.start < right.end
            } else if right.start == right.end {
                right.start > left.start && right.start < left.end
            } else {
                left.start < right.end && right.start < left.end
            };
            if overlap {
                return true;
            }
        }
    }
    false
}

fn expand_lsp_snippet(snippet: &str) -> ExpandedLspSnippet {
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Part {
        Text(String),
        Tabstop {
            index: u32,
            default: Option<Vec<Part>>,
        },
    }

    fn push_text(parts: &mut Vec<Part>, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        if let Some(Part::Text(existing)) = parts.last_mut() {
            existing.push_str(&text);
        } else {
            parts.push(Part::Text(text));
        }
    }

    fn matching_brace(chars: &[char], start: usize) -> Option<usize> {
        let mut depth = 1usize;
        let mut index = start;
        while index < chars.len() {
            if chars[index] == '\\' {
                index = (index + 2).min(chars.len());
                continue;
            }
            if chars[index] == '$' && chars.get(index + 1) == Some(&'{') {
                depth += 1;
                index += 2;
                continue;
            }
            if chars[index] == '}' {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            index += 1;
        }
        None
    }

    fn first_choice(chars: &[char]) -> String {
        let mut output = String::new();
        let mut index = 0usize;
        while index < chars.len() {
            if chars[index] == '\\' && index + 1 < chars.len() {
                output.push(chars[index + 1]);
                index += 2;
            } else if chars[index] == ',' {
                break;
            } else {
                output.push(chars[index]);
                index += 1;
            }
        }
        output
    }

    fn parse(chars: &[char]) -> Vec<Part> {
        let mut parts = Vec::new();
        let mut index = 0usize;
        while index < chars.len() {
            if chars[index] == '\\' && index + 1 < chars.len() {
                push_text(&mut parts, chars[index + 1].to_string());
                index += 2;
                continue;
            }
            if chars[index] != '$' || index + 1 >= chars.len() {
                push_text(&mut parts, chars[index].to_string());
                index += 1;
                continue;
            }

            if chars[index + 1].is_ascii_digit() {
                let mut end = index + 1;
                while end < chars.len() && chars[end].is_ascii_digit() {
                    end += 1;
                }
                let id: String = chars[index + 1..end].iter().collect();
                if let Ok(tabstop_index) = id.parse::<u32>() {
                    parts.push(Part::Tabstop {
                        index: tabstop_index,
                        default: None,
                    });
                    index = end;
                    continue;
                }
            }

            if chars[index + 1] == '{'
                && let Some(end) = matching_brace(chars, index + 2)
            {
                let content = &chars[index + 2..end];
                let digit_end = content
                    .iter()
                    .position(|character| !character.is_ascii_digit())
                    .unwrap_or(content.len());
                if digit_end > 0 {
                    let id: String = content[..digit_end].iter().collect();
                    if let Ok(tabstop_index) = id.parse::<u32>() {
                        let remainder = &content[digit_end..];
                        if remainder.is_empty() {
                            parts.push(Part::Tabstop {
                                index: tabstop_index,
                                default: None,
                            });
                            index = end + 1;
                            continue;
                        }
                        if remainder.first() == Some(&':') {
                            parts.push(Part::Tabstop {
                                index: tabstop_index,
                                default: Some(parse(&remainder[1..])),
                            });
                            index = end + 1;
                            continue;
                        }
                        if remainder.first() == Some(&'|') && remainder.last() == Some(&'|') {
                            parts.push(Part::Tabstop {
                                index: tabstop_index,
                                default: Some(vec![Part::Text(first_choice(
                                    &remainder[1..remainder.len() - 1],
                                ))]),
                            });
                            index = end + 1;
                            continue;
                        }
                    }
                }

                // Variables and transforms are intentionally left literal.
                // Preserving an unsupported construct is safer than deleting
                // server-authored text or applying only half a transform.
                push_text(&mut parts, chars[index..=end].iter().collect::<String>());
                index = end + 1;
                continue;
            }

            // `$NAME`, an unmatched `${`, and other unsupported forms remain
            // literal and are consumed normally on subsequent iterations.
            push_text(&mut parts, "$".to_string());
            index += 1;
        }
        parts
    }

    fn default_text(parts: &[Part]) -> String {
        let mut output = String::new();
        for part in parts {
            match part {
                Part::Text(text) => output.push_str(text),
                Part::Tabstop { default, .. } => {
                    if let Some(default) = default {
                        output.push_str(&default_text(default));
                    }
                }
            }
        }
        output
    }

    fn collect_defaults(parts: &[Part], defaults: &mut HashMap<u32, String>) {
        for part in parts {
            if let Part::Tabstop {
                index,
                default: Some(default),
            } = part
            {
                defaults
                    .entry(*index)
                    .or_insert_with(|| default_text(default));
                collect_defaults(default, defaults);
            }
        }
    }

    fn render(
        parts: &[Part],
        defaults: &HashMap<u32, String>,
        rendered_defaults: &mut HashSet<u32>,
        output: &mut String,
        output_chars: &mut usize,
        ranges: &mut HashMap<u32, Vec<(usize, usize)>>,
    ) {
        for part in parts {
            match part {
                Part::Text(text) => {
                    output.push_str(text);
                    *output_chars += text.chars().count();
                }
                Part::Tabstop { index, default } => {
                    let start = *output_chars;
                    if let Some(default) = default
                        && rendered_defaults.insert(*index)
                    {
                        render(
                            default,
                            defaults,
                            rendered_defaults,
                            output,
                            output_chars,
                            ranges,
                        );
                    } else if let Some(default) = defaults.get(index) {
                        output.push_str(default);
                        *output_chars += default.chars().count();
                    }
                    ranges
                        .entry(*index)
                        .or_default()
                        .push((start, *output_chars));
                }
            }
        }
    }

    let chars: Vec<char> = snippet.chars().collect();
    let parts = parse(&chars);
    let mut defaults = HashMap::new();
    collect_defaults(&parts, &mut defaults);
    let mut text = String::new();
    let mut text_chars = 0usize;
    let mut ranges = HashMap::new();
    render(
        &parts,
        &defaults,
        &mut HashSet::new(),
        &mut text,
        &mut text_chars,
        &mut ranges,
    );
    ranges
        .entry(0)
        .or_insert_with(|| vec![(text_chars, text_chars)]);

    let mut tabstops = ranges
        .into_iter()
        .map(|(index, mut ranges)| {
            ranges.sort_unstable();
            ranges.dedup();
            LspSnippetTabstop { index, ranges }
        })
        .collect::<Vec<_>>();
    tabstops.sort_by_key(|tabstop| {
        if tabstop.index == 0 {
            (1, 0)
        } else {
            (0, tabstop.index)
        }
    });
    let cursor_char_offset = tabstops
        .iter()
        .find(|tabstop| tabstop.index == 0)
        .and_then(|tabstop| tabstop.ranges.first())
        .map_or(text_chars, |(start, _)| *start);

    ExpandedLspSnippet {
        text,
        cursor_char_offset,
        tabstops,
    }
}

fn normalize_lsp_snippet_input(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_markdown_file(editor: &Editor, path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    editor
        .language_registry
        .detect_by_extension(&path_str)
        .is_some_and(|lang| lang.name.eq_ignore_ascii_case("markdown"))
}

fn ranked_markdown_link_candidates(
    file_list: &[String],
    project_root: &Path,
    doc_path: &Path,
    typed_fragment: &str,
    max_candidates: usize,
) -> Vec<String> {
    let query = normalize_link_query(typed_fragment);
    let doc_rel_dir = doc_path
        .strip_prefix(project_root)
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_default();

    let mut all_candidates = file_list
        .iter()
        .map(|rel| {
            let rel_path = relative_path_from(&doc_rel_dir, Path::new(rel));
            path_to_slash_string(&rel_path)
        })
        .collect::<Vec<_>>();
    all_candidates.sort();
    all_candidates.dedup();

    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    let mut rest = Vec::new();
    for candidate in all_candidates {
        if query.is_empty() || candidate == query {
            exact.push(candidate);
        } else if candidate.starts_with(&query) {
            prefix.push(candidate);
        } else {
            rest.push(candidate);
        }
    }

    if !exact.is_empty() || !prefix.is_empty() {
        exact.sort();
        prefix.sort();
        rest.sort();
        exact.extend(prefix);
        exact.extend(rest);
        exact.truncate(max_candidates);
        return exact;
    }

    let mut fuzzy = Vec::new();
    let mut remainder = Vec::new();
    for candidate in rest {
        if let Some((score, _)) = fuzzy_match(&candidate, &query) {
            fuzzy.push((score, candidate));
        } else {
            remainder.push(candidate);
        }
    }

    fuzzy.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    remainder.sort();

    let mut ranked = fuzzy.into_iter().map(|(_, c)| c).collect::<Vec<_>>();
    ranked.extend(remainder);
    ranked.truncate(max_candidates);
    ranked
}

fn normalize_link_query(query: &str) -> String {
    if let Some(stripped) = query.strip_prefix("./") {
        stripped.to_string()
    } else {
        query.to_string()
    }
}

fn path_to_slash_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn relative_path_from(base: &Path, target: &Path) -> PathBuf {
    let base_components = normalize_relative_components(base);
    let target_components = normalize_relative_components(target);

    let mut common_len = 0usize;
    while common_len < base_components.len()
        && common_len < target_components.len()
        && base_components[common_len] == target_components[common_len]
    {
        common_len += 1;
    }

    let mut rel = PathBuf::new();
    for _ in common_len..base_components.len() {
        rel.push("..");
    }
    for comp in &target_components[common_len..] {
        rel.push(comp);
    }

    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    rel
}

fn normalize_relative_components(path: &Path) -> Vec<String> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => components.push(value.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if components.last().is_some_and(|c| c != "..") {
                    components.pop();
                } else {
                    components.push("..".to_string());
                }
            }
            Component::Prefix(_) | Component::RootDir => {}
        }
    }
    components
}

fn browser_open_command(url: &str) -> (&'static str, Vec<String>) {
    #[cfg(target_os = "windows")]
    {
        (
            "cmd",
            vec![
                "/C".to_string(),
                "start".to_string(),
                "".to_string(),
                format!("\"{url}\""),
            ],
        )
    }
    #[cfg(target_os = "macos")]
    {
        ("open", vec![url.to_string()])
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        ("xdg-open", vec![url.to_string()])
    }
}

pub fn spawn_open_url(url: &str) -> std::io::Result<()> {
    let (program, args) = browser_open_command(url);
    std::process::Command::new(program)
        .args(args)
        .spawn()
        .map(|_| ())
}

fn should_show_home_screen(start_path: Option<&Path>, editor: &Editor) -> bool {
    if !editor.is_single_clean_scratch() {
        return false;
    }
    match start_path {
        None => true,
        Some(path) => path.is_dir(),
    }
}

fn home_screen_update_notice_from_status(status: &UpgradeCheckStatus) -> Option<String> {
    match status {
        UpgradeCheckStatus::UpdateAvailable { latest, .. } => {
            Some(format!("Update available: v{} (gargo --update)", latest))
        }
        UpgradeCheckStatus::UpToDate { .. } => None,
    }
}

fn home_screen_notice_from_cache(cache: &UpdateCheckCache) -> Option<String> {
    if cache.has_update {
        Some(format!(
            "Update available: v{} (gargo --update)",
            cache.latest_version
        ))
    } else {
        None
    }
}

fn update_check_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update_check.toml")
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn load_update_check_cache(data_dir: &Path) -> Option<UpdateCheckCache> {
    let path = update_check_cache_path(data_dir);
    let content = fs::read_to_string(path).ok()?;
    toml::from_str(&content).ok()
}

fn load_fresh_update_check_cache(data_dir: &Path, now_secs: u64) -> Option<UpdateCheckCache> {
    let cache = load_update_check_cache(data_dir)?;
    if cache.current_version != env!("CARGO_PKG_VERSION") {
        return None;
    }
    if now_secs.saturating_sub(cache.checked_at_unix_secs) > UPDATE_CHECK_CACHE_TTL_SECS {
        return None;
    }
    Some(cache)
}

fn write_update_check_cache(data_dir: &Path, cache: &UpdateCheckCache) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("failed to create data dir: {e}"))?;
    let content =
        toml::to_string(cache).map_err(|e| format!("failed to serialize update cache: {e}"))?;
    fs::write(update_check_cache_path(data_dir), content)
        .map_err(|e| format!("failed to write update cache: {e}"))
}

fn is_home_screen_insert_entry(action: &CoreAction) -> bool {
    matches!(
        action,
        CoreAction::ChangeMode(mode::Mode::Insert)
            | CoreAction::InsertAfterCursor
            | CoreAction::InsertAtLineStart
            | CoreAction::InsertAtLineEnd
            | CoreAction::OpenLineBelow
    )
}

fn core_action_updates_git_gutter(action: &CoreAction) -> bool {
    matches!(
        action,
        CoreAction::InsertChar(_)
            | CoreAction::InsertText(_)
            | CoreAction::InsertNewline
            | CoreAction::DeleteForward
            | CoreAction::DeleteBackward
            | CoreAction::KillLine
            | CoreAction::DeleteSelection
            | CoreAction::Paste
            | CoreAction::Indent
            | CoreAction::Dedent
            | CoreAction::WrapSelection { .. }
            | CoreAction::Undo
            | CoreAction::Redo
            | CoreAction::OpenLineBelow
            | CoreAction::InsertAfterCursor
            | CoreAction::InsertAtLineStart
            | CoreAction::InsertAtLineEnd
    )
}

fn core_action_records_recent_edit(action: &CoreAction) -> bool {
    matches!(
        action,
        CoreAction::InsertChar(_)
            | CoreAction::InsertText(_)
            | CoreAction::InsertNewline
            | CoreAction::DeleteForward
            | CoreAction::DeleteBackward
            | CoreAction::KillLine
            | CoreAction::DeleteSelection
            | CoreAction::Paste
            | CoreAction::Indent
            | CoreAction::Dedent
            | CoreAction::WrapSelection { .. }
            | CoreAction::Undo
            | CoreAction::Redo
            | CoreAction::OpenLineBelow
            | CoreAction::InsertAfterCursor
            | CoreAction::InsertAtLineStart
            | CoreAction::InsertAtLineEnd
    )
}

fn app_action_refreshes_git_status(action: &AppAction) -> bool {
    matches!(
        action,
        AppAction::Buffer(BufferAction::Save)
            | AppAction::Buffer(BufferAction::SaveBufferAs(_))
            | AppAction::Buffer(BufferAction::RefreshBuffer)
            | AppAction::Buffer(BufferAction::CloseBuffer)
            | AppAction::Workspace(WorkspaceAction::OpenExplorerPopup)
            | AppAction::Project(ProjectAction::OpenProjectRootPicker)
            | AppAction::Project(ProjectAction::OpenRecentProjectPicker)
            | AppAction::Workspace(WorkspaceAction::ToggleExplorer)
            | AppAction::Workspace(WorkspaceAction::ToggleChangedFilesSidebar)
            | AppAction::Workspace(WorkspaceAction::RevealInExplorer)
            | AppAction::Project(ProjectAction::ChangeProjectRoot(_))
            | AppAction::Project(ProjectAction::SwitchToRecentProject(_))
            | AppAction::Workspace(WorkspaceAction::OpenCommandPalette)
            | AppAction::Workspace(WorkspaceAction::OpenFilePicker)
            | AppAction::Workspace(WorkspaceAction::OpenGlobalSearch)
            | AppAction::Workspace(WorkspaceAction::OpenGitView)
            | AppAction::Workspace(WorkspaceAction::OpenGitBranchPicker)
            | AppAction::Project(ProjectAction::SwitchGitBranch(_))
            | AppAction::Buffer(BufferAction::OpenFileFromGitView { .. })
    )
}

fn app_action_refreshes_active_doc(action: &AppAction) -> bool {
    matches!(
        action,
        AppAction::Buffer(BufferAction::Save)
            | AppAction::Buffer(BufferAction::SaveBufferAs(_))
            | AppAction::Buffer(BufferAction::RefreshBuffer)
            | AppAction::Lifecycle(LifecycleAction::OpenConfigFile)
            | AppAction::Window(WindowAction::WindowSplit(_))
            | AppAction::Window(WindowAction::WindowFocus(_))
            | AppAction::Window(WindowAction::WindowFocusNext)
            | AppAction::Window(WindowAction::WindowCloseCurrent)
            | AppAction::Window(WindowAction::WindowCloseOthers)
            | AppAction::Window(WindowAction::WindowSwap(_))
            | AppAction::Window(WindowAction::WindowFocusByCreationIndex(_))
            | AppAction::Buffer(BufferAction::OpenFileFromGitView { .. })
            | AppAction::Buffer(BufferAction::OpenFileFromExplorerPopup(_))
            | AppAction::Buffer(BufferAction::OpenFileFromExplorer(_))
            | AppAction::Buffer(BufferAction::OpenProjectFile(_))
            | AppAction::Project(ProjectAction::ChangeProjectRoot(_))
            | AppAction::Project(ProjectAction::SwitchToRecentProject(_))
            | AppAction::Buffer(BufferAction::OpenProjectFileAt { .. })
            | AppAction::Workspace(WorkspaceAction::OpenInEditorDiffView)
            | AppAction::Workspace(WorkspaceAction::OpenSearchResultsBuffer { .. })
            | AppAction::Workspace(WorkspaceAction::OpenGitCommitMessageBuffer)
            | AppAction::Buffer(BufferAction::SwitchBufferById(_))
            | AppAction::Navigation(NavigationAction::JumpOlder)
            | AppAction::Navigation(NavigationAction::JumpNewer)
            | AppAction::Navigation(NavigationAction::JumpToListIndex(_))
    )
}

fn path_is_within_project_root(project_root: &Path, file_path: &Path) -> bool {
    if file_path.strip_prefix(project_root).is_ok() {
        return true;
    }

    let Ok(root) = std::fs::canonicalize(project_root) else {
        return false;
    };
    let Ok(file) = std::fs::canonicalize(file_path) else {
        return false;
    };

    file.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lsp_types::{
        LspDocumentChange, LspTextDocumentEdit, LspTextEdit, LspVersionedTextDocumentIdentifier,
        LspWorkspaceEdit,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use crossterm::style::Color;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;
    use tempfile::tempdir;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    struct WorkingDirGuard {
        original: PathBuf,
    }

    struct DismissAwareLateCompletionPlugin {
        pending: Option<(LspCompletionContext, Vec<LspCompletionItem>)>,
        closed_contexts: Arc<Mutex<Vec<LspCompletionContext>>>,
    }

    impl crate::plugin::types::Plugin for DismissAwareLateCompletionPlugin {
        fn id(&self) -> &str {
            "dismiss-aware-late-completion"
        }

        fn commands(&self) -> &[crate::plugin::types::PluginCommandSpec] {
            &[]
        }

        fn on_command(&mut self, _command_id: &str, _ctx: &PluginContext) -> Vec<PluginOutput> {
            Vec::new()
        }

        fn on_event(&mut self, event: &PluginEvent, _ctx: &PluginContext) -> Vec<PluginOutput> {
            let PluginEvent::LspCompletionClosed { context } = event else {
                return Vec::new();
            };
            self.closed_contexts.lock().unwrap().push(context.clone());
            if self
                .pending
                .as_ref()
                .is_some_and(|(pending_context, _)| pending_context == context)
            {
                self.pending = None;
            }
            Vec::new()
        }

        fn poll(&mut self, _ctx: &PluginContext) -> Vec<PluginOutput> {
            self.pending
                .take()
                .map(|(context, items)| PluginOutput::ShowLspCompletions { context, items })
                .into_iter()
                .collect()
        }
    }

    impl WorkingDirGuard {
        fn set(path: &Path) -> Self {
            let original = std::env::current_dir().expect("read current dir");
            std::env::set_current_dir(path).expect("switch current dir");
            Self { original }
        }
    }

    impl Drop for WorkingDirGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.original);
        }
    }

    fn test_app_with_text(text: &str) -> App {
        let mut editor = Editor::new();
        editor.active_buffer_mut().insert_text(text);
        editor.active_buffer_mut().cursors[0] = 0;
        App::new(editor, Config::default(), Some(Path::new(".")))
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git command failed: git {}\nstdout={}\nstderr={}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn run_git_output(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git command failed: git {}\nstdout={}\nstderr={}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn browser_open_command_uses_open_on_macos() {
        let (program, args) = browser_open_command("https://example.com");
        assert_eq!(program, "open");
        assert_eq!(args, vec!["https://example.com".to_string()]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn browser_open_command_uses_cmd_start_on_windows() {
        let (program, args) = browser_open_command("https://example.com");
        assert_eq!(program, "cmd");
        assert_eq!(
            args,
            vec![
                "/C".to_string(),
                "start".to_string(),
                "".to_string(),
                "\"https://example.com\"".to_string()
            ]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn browser_open_command_quotes_windows_url_with_query_delimiters() {
        let (_, args) = browser_open_command("https://example.com/?a=1&b=2");
        assert_eq!(
            args,
            vec![
                "/C".to_string(),
                "start".to_string(),
                "".to_string(),
                "\"https://example.com/?a=1&b=2\"".to_string()
            ]
        );
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    #[test]
    fn browser_open_command_uses_xdg_open_on_unix() {
        let (program, args) = browser_open_command("https://example.com");
        assert_eq!(program, "xdg-open");
        assert_eq!(args, vec!["https://example.com".to_string()]);
    }

    /// Canonicalize a temp-dir path. On macOS `tempdir()` returns `/var/...`
    /// but the app canonicalizes to `/private/var/...` internally — comparing
    /// against the raw path would never match.
    fn canonical(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap()
    }

    fn repo_with_modified_file() -> (tempfile::TempDir, PathBuf) {
        let temp = tempdir().expect("create temp dir");
        run_git(temp.path(), &["init"]);
        run_git(temp.path(), &["config", "user.name", "gargo-test"]);
        run_git(
            temp.path(),
            &["config", "user.email", "gargo-test@example.com"],
        );

        let file = temp.path().join("sample.txt");
        fs::write(&file, "line1\n").expect("write initial file");
        run_git(temp.path(), &["add", "sample.txt"]);
        run_git(temp.path(), &["commit", "-m", "init"]);

        fs::write(&file, "line1\nline2\n").expect("write modified file");
        let canonical_file = canonical(&file);
        (temp, canonical_file)
    }

    fn drain_git_runtime_events(app: &App) -> Vec<GitRuntimeEvent> {
        let Some(runtime) = &app.git_runtime else {
            return Vec::new();
        };

        let mut events = Vec::new();
        while let Ok(event) = runtime.event_rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn home_screen_active_on_no_arg_startup() {
        let editor = Editor::new();
        let app = App::new(editor, Config::default(), None);
        assert!(app.is_home_screen_active());
    }

    #[test]
    fn frame_tick_keeps_autoscrolling_while_drag_rests_on_top_row() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
            MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }
        }

        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let mut app = test_app_with_text(&text);
        app.last_term_cols = 80;
        app.last_term_rows = 24;
        app.editor.active_buffer_mut().scroll_offset = 50;

        // Full input path, as App::run drives it: the compositor captures the
        // gesture and emits actions, dispatch routes them to the handlers.
        let down =
            app.compositor
                .handle_mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 10));
        let EventResult::Action(action) = down else {
            panic!("mouse down over a pane must emit BufferClick, got {down:?}");
        };
        app.dispatch_action(action);
        let drag =
            app.compositor
                .handle_mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 10, 0));
        let EventResult::Action(action) = drag else {
            panic!("captured drag must emit BufferDrag, got {drag:?}");
        };
        app.dispatch_action(action);
        assert_eq!(app.editor.active_buffer().scroll_offset, 49);

        // No further mouse events: the per-frame tick must keep scrolling
        // once the step interval elapses.
        std::thread::sleep(Duration::from_millis(60));
        app.tick_drag_autoscroll();
        assert_eq!(
            app.editor.active_buffer().scroll_offset,
            48,
            "frame tick must scroll while the drag rests on the top row"
        );

        // Releasing the button clears the compositor's capture; the next
        // tick disarms without scrolling.
        app.compositor
            .handle_mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
        std::thread::sleep(Duration::from_millis(60));
        app.tick_drag_autoscroll();
        assert_eq!(app.editor.active_buffer().scroll_offset, 48);
        assert!(app.drag_autoscroll.is_none());
    }

    #[test]
    fn drag_at_pane_edges_autoscrolls_selection() {
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let mut app = test_app_with_text(&text);
        app.last_term_cols = 80;
        app.last_term_rows = 24; // editor pane: rows 0..=21 (status/notification take 2)
        let buffer_id = app.editor.active_buffer().id;
        app.editor.active_buffer_mut().scroll_offset = 50;

        // Mouse-down mid-pane seeds the drag anchor.
        app.handle_buffer_click(buffer_id, 10, 10);
        assert!(app.drag_anchor.is_some(), "click must seed the drag anchor");

        // Dragging onto the pane's top row scrolls one line into the text
        // above and moves the selection head to the newly revealed line.
        app.handle_buffer_drag(buffer_id, 10, 0);
        let doc = app.editor.active_buffer();
        assert_eq!(doc.scroll_offset, 49, "top-edge drag must scroll up");
        assert_eq!(doc.rope.char_to_line(doc.cursors[0]), 49);
        assert!(doc.selections[0].is_some(), "drag must extend a selection");
        assert!(
            app.drag_autoscroll.is_some(),
            "edge drag must arm auto-scroll"
        );

        // A second drag event before the step interval elapses is throttled.
        app.handle_buffer_drag(buffer_id, 10, 0);
        assert_eq!(app.editor.active_buffer().scroll_offset, 49);

        // Dragging back inside the pane disarms auto-scroll.
        app.handle_buffer_drag(buffer_id, 10, 10);
        assert!(app.drag_autoscroll.is_none());

        // Dragging past the pane's bottom edge scrolls down and pins the
        // selection head on the bottom visible line.
        app.handle_buffer_drag(buffer_id, 10, 30);
        let doc = app.editor.active_buffer();
        assert_eq!(doc.scroll_offset, 50, "bottom-edge drag must scroll down");
        assert_eq!(doc.rope.char_to_line(doc.cursors[0]), 50 + 22 - 1);
        assert!(app.drag_autoscroll.is_some());
    }

    #[test]
    fn path_within_project_root_accepts_direct_and_canonicalized_matches() {
        let temp = tempdir().expect("create temp dir");
        let root = temp.path().join("repo");
        let nested = root.join("src");
        fs::create_dir_all(&nested).expect("create nested dir");
        let file = nested.join("main.rs");
        fs::write(&file, "fn main() {}\n").expect("write file");

        assert!(path_is_within_project_root(&root, &file));

        let relative_dot = root.join("src/../src/main.rs");
        assert!(path_is_within_project_root(&root, &relative_dot));

        let outside = temp.path().join("outside.rs");
        fs::write(&outside, "fn outside() {}\n").expect("write outside file");
        assert!(!path_is_within_project_root(&root, &outside));
    }

    #[test]
    fn open_config_file_outside_project_keeps_editor_responsive() {
        let _guard = env_lock();
        let temp = tempdir().expect("create temp dir");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).expect("create repo dir");
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "gargo-test"]);
        run_git(&repo, &["config", "user.email", "gargo-test@example.com"]);

        let repo_file = repo.join("README.md");
        fs::write(&repo_file, "# repo\n").expect("write repo file");
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);

        let config_home = temp.path().join("config-home");
        let gargo_dir = config_home.join("gargo");
        fs::create_dir_all(&gargo_dir).expect("create config dir");
        let config_path = gargo_dir.join("config.toml");
        fs::write(
            &config_path,
            "debug = true\nshow_line_number = true\nhorizontal_scroll_margin = 5\n",
        )
        .expect("write config file");

        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", &config_home);
        }

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(repo_file.to_str().expect("repo path utf-8"));
        let mut app = App::new(editor, config, Some(repo_file.as_path()));

        drain_git_runtime_events(&app);

        let action = Action::App(AppAction::Lifecycle(LifecycleAction::OpenConfigFile));
        assert!(!app.dispatch_action(action));

        assert_eq!(
            app.editor.active_buffer().file_path.as_deref(),
            Some(config_path.as_path())
        );
        assert!(!app.active_buffer_should_refresh_project_scoped_state());

        std::thread::sleep(Duration::from_millis(20));
        let runtime_events = drain_git_runtime_events(&app);
        assert!(
            !runtime_events.iter().any(|event| matches!(
                event,
                GitRuntimeEvent::DocumentGutterUpdated { doc_id, .. }
                    if *doc_id == app.editor.active_buffer().id
            )),
            "external config buffer should not queue project-scoped git refresh events"
        );

        let initial_line = app.editor.active_buffer().cursor_line();
        assert!(!app.dispatch_action(Action::Core(CoreAction::MoveDown)));
        assert_eq!(app.editor.active_buffer().cursor_line(), initial_line + 1);

        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
    }

    #[test]
    fn home_screen_inactive_when_starting_from_file_path() {
        let temp = tempdir().unwrap();
        let file_path = temp.path().join("startup.txt");
        fs::write(&file_path, "hello").unwrap();

        let editor = Editor::open(&file_path.to_string_lossy());
        let app = App::new(editor, Config::default(), Some(file_path.as_path()));
        assert!(!app.is_home_screen_active());
    }

    #[test]
    fn startup_relative_directory_uses_explicit_path_chain_for_project_root() {
        let _guard = env_lock();
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let cwd_repo = workspace.join("cwd-repo");
        let target_dir = workspace.join("outside").join("nested");
        fs::create_dir_all(cwd_repo.join(".git")).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        let _wd = WorkingDirGuard::set(&cwd_repo);
        let app = App::new(
            Editor::new(),
            Config::default(),
            Some(Path::new("../outside/nested")),
        );

        assert_eq!(app.project_root, fs::canonicalize(&target_dir).unwrap());
    }

    #[test]
    fn home_screen_insert_mode_activation_materializes_scratch() {
        let editor = Editor::new();
        let mut app = App::new(editor, Config::default(), None);
        assert!(app.is_home_screen_active());

        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));

        assert!(!app.is_home_screen_active());
        assert_eq!(app.editor.mode, mode::Mode::Insert);
    }

    #[test]
    fn home_screen_insert_entry_actions_materialize_scratch() {
        let actions = [
            CoreAction::InsertAfterCursor,
            CoreAction::InsertAtLineStart,
            CoreAction::InsertAtLineEnd,
            CoreAction::OpenLineBelow,
        ];

        for action in actions {
            let editor = Editor::new();
            let mut app = App::new(editor, Config::default(), None);
            assert!(app.is_home_screen_active());

            app.dispatch(Action::Core(action));

            assert!(!app.is_home_screen_active());
            assert_eq!(app.editor.mode, mode::Mode::Insert);
        }
    }

    #[test]
    fn home_screen_non_insert_action_keeps_home_active() {
        let editor = Editor::new();
        let mut app = App::new(editor, Config::default(), None);
        assert!(app.is_home_screen_active());

        app.dispatch(Action::Core(CoreAction::MoveRight));

        assert!(app.is_home_screen_active());
        assert_eq!(app.editor.mode, mode::Mode::Normal);
    }

    #[test]
    fn update_check_cache_round_trip_and_ttl() {
        let temp = tempdir().unwrap();
        let data_dir = temp.path().join("gargo");
        let now = 1_700_000_000u64;
        let cache = UpdateCheckCache {
            checked_at_unix_secs: now,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            latest_version: "9.9.9".to_string(),
            has_update: true,
        };

        write_update_check_cache(&data_dir, &cache).expect("write cache");

        assert_eq!(load_update_check_cache(&data_dir), Some(cache.clone()));
        assert_eq!(
            load_fresh_update_check_cache(&data_dir, now + UPDATE_CHECK_CACHE_TTL_SECS - 1),
            Some(cache.clone())
        );
        assert_eq!(
            load_fresh_update_check_cache(&data_dir, now + UPDATE_CHECK_CACHE_TTL_SECS + 1),
            None
        );
        assert_eq!(
            home_screen_notice_from_cache(&cache),
            Some("Update available: v9.9.9 (gargo --update)".to_string())
        );
    }

    #[test]
    fn stale_or_mismatched_update_cache_is_ignored() {
        let temp = tempdir().unwrap();
        let data_dir = temp.path().join("gargo");
        let now = 1_700_000_000u64;
        let stale = UpdateCheckCache {
            checked_at_unix_secs: now.saturating_sub(UPDATE_CHECK_CACHE_TTL_SECS + 10),
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            latest_version: "9.9.9".to_string(),
            has_update: true,
        };
        write_update_check_cache(&data_dir, &stale).expect("write stale cache");
        assert_eq!(load_fresh_update_check_cache(&data_dir, now), None);

        let mismatched = UpdateCheckCache {
            checked_at_unix_secs: now,
            current_version: "0.0.1".to_string(),
            latest_version: "9.9.9".to_string(),
            has_update: true,
        };
        write_update_check_cache(&data_dir, &mismatched).expect("write mismatched cache");
        assert_eq!(load_fresh_update_check_cache(&data_dir, now), None);
    }

    #[test]
    fn home_screen_open_project_file_materializes_scratch() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let file_path = canonical(temp.path()).join("picked.txt");
        fs::write(&file_path, "hello").unwrap();

        let editor = Editor::new();
        let mut app = App::new(editor, Config::default(), Some(temp.path()));
        assert!(app.is_home_screen_active());

        app.dispatch(Action::App(AppAction::Buffer(
            BufferAction::OpenProjectFile("picked.txt".to_string()),
        )));

        assert!(!app.is_home_screen_active());
        assert_eq!(
            app.editor.active_buffer().file_path.as_ref(),
            Some(&file_path)
        );
    }

    #[test]
    fn lazy_file_index_populates_async_after_startup() {
        let temp = tempdir().expect("create temp dir");
        fs::create_dir(temp.path().join(".git")).expect("create git dir");
        fs::write(temp.path().join("first.txt"), "hello").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        config.performance.file_index.mode = FileIndexMode::Lazy;
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        assert!(app.file_index_loading);
        assert!(app.file_index_requested_for_root);
        assert!(app.file_list.is_empty());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.file_index_loading && std::time::Instant::now() < deadline {
            app.poll_file_index_runtime();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(!app.file_index_loading);
        assert!(app.file_index_requested_for_root);
        assert!(app.file_list.contains(&"first.txt".to_string()));
    }

    #[test]
    fn lazy_file_index_global_search_uses_startup_prefetch() {
        let temp = tempdir().expect("create temp dir");
        fs::create_dir(temp.path().join(".git")).expect("create git dir");
        fs::write(temp.path().join("first.txt"), "hello").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        config.performance.file_index.mode = FileIndexMode::Lazy;
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        assert!(app.file_index_requested_for_root);

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenGlobalSearch,
        )));
        assert!(app.file_index_requested_for_root);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.file_index_loading && std::time::Instant::now() < deadline {
            app.poll_file_index_runtime();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(!app.file_index_loading);
        assert!(app.file_list.contains(&"first.txt".to_string()));
    }

    #[test]
    fn lazy_prefetch_skips_when_runtime_unavailable_and_on_demand_still_collects() {
        let temp = tempdir().expect("create temp dir");
        fs::create_dir(temp.path().join(".git")).expect("create git dir");
        fs::write(temp.path().join("first.txt"), "hello").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        config.performance.file_index.mode = FileIndexMode::Lazy;
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.file_index_runtime = None;
        app.file_index_loading = false;
        app.file_index_requested_for_root = false;
        app.file_list.clear();

        app.start_lazy_file_index_prefetch_if_possible();
        assert!(!app.file_index_loading);
        assert!(!app.file_index_requested_for_root);
        assert!(app.file_list.is_empty());

        app.ensure_file_index_started_if_needed();
        assert!(!app.file_index_loading);
        assert!(app.file_index_requested_for_root);
        assert!(app.file_list.contains(&"first.txt".to_string()));
    }

    #[test]
    fn git_index_prefetch_populates_async_after_startup() {
        let temp = tempdir().expect("create temp dir");
        run_git(temp.path(), &["init"]);
        run_git(temp.path(), &["config", "user.name", "gargo-test"]);
        run_git(
            temp.path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        fs::write(temp.path().join("main.txt"), "hello\n").expect("write file");
        run_git(temp.path(), &["add", "main.txt"]);
        run_git(temp.path(), &["commit", "-m", "init"]);
        run_git(temp.path(), &["branch", "feature/ui"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        assert!(app.git_index_loading);
        assert!(app.git_index_requested_for_root);

        // Wait for the full snapshot (including branch previews) to arrive.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_git_index_runtime();
            if app
                .git_index_snapshot
                .branches
                .iter()
                .any(|entry| entry.name == "feature/ui")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for branch previews"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(!app.git_index_loading);
        assert!(app.git_index_requested_for_root);
    }

    #[test]
    fn open_git_view_uses_active_buffer_repo_root() {
        let temp = tempdir().expect("create temp dir");
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(&repo_a).expect("create repo_a");
        fs::create_dir_all(&repo_b).expect("create repo_b");

        fs::write(repo_a.join("a.txt"), "a\n").expect("write repo_a file");
        run_git(repo_a.as_path(), &["init"]);
        run_git(repo_a.as_path(), &["config", "user.name", "gargo-test"]);
        run_git(
            repo_a.as_path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        run_git(repo_a.as_path(), &["add", "a.txt"]);
        run_git(repo_a.as_path(), &["commit", "-m", "init-a"]);

        fs::write(repo_b.join("b.txt"), "b\n").expect("write repo_b file");
        run_git(repo_b.as_path(), &["init"]);
        run_git(repo_b.as_path(), &["config", "user.name", "gargo-test"]);
        run_git(
            repo_b.as_path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        run_git(repo_b.as_path(), &["add", "b.txt"]);
        run_git(repo_b.as_path(), &["commit", "-m", "init-b"]);
        run_git(repo_b.as_path(), &["switch", "-c", "feature/b"]);
        fs::write(repo_b.join("b.txt"), "b\nchanged\n").expect("modify repo_b file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo_a.as_path()));

        let repo_b_file = repo_b.join("b.txt");
        app.editor.open_file(&repo_b_file.to_string_lossy());

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenGitView,
        )));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_git_index_runtime();
            if let Some(git_view) = app.compositor.git_view_mut()
                && git_view.branch_name() == "feature/b"
                && git_view
                    .changed_entries()
                    .iter()
                    .any(|entry| entry.path == "b.txt")
                && git_view.message_text() != Some("Loading git index...")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for repo_b git view snapshot"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn open_file_from_git_view_resolves_path_from_project_root() {
        let temp = tempdir().expect("create temp dir");
        run_git(temp.path(), &["init"]);
        run_git(temp.path(), &["config", "user.name", "gargo-test"]);
        run_git(
            temp.path(),
            &["config", "user.email", "gargo-test@example.com"],
        );

        let nested = temp.path().join("nested");
        fs::create_dir_all(&nested).expect("create nested dir");
        let root_file_raw = temp.path().join("root.txt");
        fs::write(&root_file_raw, "root-content\n").expect("write root file");
        let root_file = canonical(&root_file_raw);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(nested.as_path()));

        app.dispatch(Action::App(AppAction::Buffer(
            BufferAction::OpenFileFromGitView {
                path: "root.txt".to_string(),
                line: None,
            },
        )));

        assert_eq!(
            app.editor.active_buffer().file_path.as_ref(),
            Some(&root_file)
        );
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "root-content\n"
        );
    }

    #[test]
    fn open_file_from_git_view_sets_cursor_to_first_changed_line() {
        let (repo, file) = repo_with_modified_file();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        let mut git_view = GitView::new(repo.path().to_path_buf());
        let action = match git_view.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            EventResult::Action(action) => action,
            _ => panic!("expected git view enter to emit an action"),
        };

        app.dispatch(action);

        assert_eq!(app.editor.active_buffer().file_path.as_ref(), Some(&file));
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn close_git_commit_message_buffer_commits_with_stripped_message() {
        let (repo, _) = repo_with_modified_file();
        run_git(repo.path(), &["add", "sample.txt"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenGitCommitMessageBuffer,
        )));

        assert!(app.is_active_git_commit_buffer());
        {
            let doc = app.editor.active_buffer_mut();
            doc.rope = ropey::Rope::from_str("feat: add line2\n\n# comment\n\nmore detail\n");
            doc.dirty = true;
            doc.cursors = vec![0];
        }

        app.dispatch(Action::App(AppAction::Buffer(BufferAction::CloseBuffer)));

        let subject = run_git_output(repo.path(), &["log", "-1", "--pretty=%s"]);
        let body = run_git_output(repo.path(), &["log", "-1", "--pretty=%b"]);
        assert_eq!(subject, "feat: add line2");
        assert_eq!(body, "more detail");
    }

    #[test]
    fn close_git_commit_message_buffer_with_empty_message_aborts_commit() {
        let (repo, _) = repo_with_modified_file();
        run_git(repo.path(), &["add", "sample.txt"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenGitCommitMessageBuffer,
        )));
        {
            let doc = app.editor.active_buffer_mut();
            doc.rope = ropey::Rope::from_str("# comment only\n\n");
            doc.dirty = true;
            doc.cursors = vec![0];
        }

        app.dispatch(Action::App(AppAction::Buffer(BufferAction::CloseBuffer)));

        let commit_count = run_git_output(repo.path(), &["rev-list", "--count", "HEAD"]);
        assert_eq!(commit_count, "1");
        assert!(
            app.editor
                .message
                .as_deref()
                .unwrap_or("")
                .contains("Commit aborted")
        );
    }

    #[test]
    fn open_git_branch_picker_shows_local_branches() {
        let temp = tempdir().expect("create temp dir");
        run_git(temp.path(), &["init"]);
        run_git(temp.path(), &["config", "user.name", "gargo-test"]);
        run_git(
            temp.path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        fs::write(temp.path().join("main.txt"), "hello\n").expect("write file");
        run_git(temp.path(), &["add", "main.txt"]);
        run_git(temp.path(), &["commit", "-m", "init"]);
        run_git(temp.path(), &["branch", "feature/ui"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenGitBranchPicker,
        )));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_git_index_runtime();
            if let Some(palette) = app.compositor.palette_mut()
                && palette
                    .candidates
                    .iter()
                    .any(|entry| entry.label.contains("feature/ui"))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for branch picker entries"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        {
            let palette = app
                .compositor
                .palette_mut()
                .expect("branch picker should be opened");
            assert_eq!(
                palette.mode,
                crate::ui::overlays::palette::PaletteMode::GitBranchPicker
            );
        }
        assert!(app.git_index_requested_for_root);
    }

    #[test]
    fn switch_git_branch_action_changes_current_branch() {
        let temp = tempdir().expect("create temp dir");
        run_git(temp.path(), &["init"]);
        run_git(temp.path(), &["config", "user.name", "gargo-test"]);
        run_git(
            temp.path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        fs::write(temp.path().join("main.txt"), "hello\n").expect("write file");
        run_git(temp.path(), &["add", "main.txt"]);
        run_git(temp.path(), &["commit", "-m", "init"]);
        run_git(temp.path(), &["branch", "feature/ui"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::SwitchGitBranch("feature/ui".to_string()),
        )));

        let current = run_git_output(temp.path(), &["branch", "--show-current"]);
        assert_eq!(current, "feature/ui");
    }

    #[test]
    fn open_in_editor_diff_view_creates_new_scratch_when_active_buffer_is_file() {
        let (repo, file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&file.to_string_lossy());
        let mut app = App::new(editor, config, Some(repo.path()));
        let before_id = app.editor.active_buffer().id;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));

        assert_ne!(app.editor.active_buffer().id, before_id);
        assert!(app.editor.active_buffer().file_path.is_none());
        assert!(
            app.editor
                .active_buffer()
                .rope
                .to_string()
                .contains("diff --git")
        );
        assert!(
            app.in_editor_diff_buffers
                .contains_key(&app.editor.active_buffer().id)
        );
    }

    #[test]
    fn open_in_editor_diff_view_reuses_active_scratch_buffer() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));
        let scratch_id = app.editor.active_buffer().id;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));

        assert_eq!(app.editor.active_buffer().id, scratch_id);
        assert!(app.editor.active_buffer().file_path.is_none());
        assert!(
            app.editor
                .active_buffer()
                .rope
                .to_string()
                .contains("IN-EDITOR DIFF VIEW")
        );
        assert!(app.in_editor_diff_buffers.contains_key(&scratch_id));
    }

    #[test]
    fn open_in_editor_diff_view_sets_diff_language_for_active_buffer() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));

        assert_eq!(app.editor.active_language_name(), Some("Diff"));
    }

    #[test]
    fn home_screen_open_in_editor_diff_view_materializes_immediately() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));
        assert!(app.is_home_screen_active());

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));

        assert!(!app.is_home_screen_active());
        assert!(app.editor.active_buffer().file_path.is_none());
        assert!(
            app.editor
                .active_buffer()
                .rope
                .to_string()
                .contains("IN-EDITOR DIFF VIEW")
        );
    }

    #[test]
    fn gd_on_in_editor_diff_line_opens_file_at_target() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));
        let diff_text = app.editor.active_buffer().rope.to_string();
        let target_line = diff_text
            .lines()
            .position(|line| line == "+line2")
            .expect("added line should exist in diff buffer");
        app.editor
            .active_buffer_mut()
            .set_cursor_line_char(target_line, 0);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::RunPluginCommand {
                id: "lsp.goto_definition".to_string(),
            },
        )));

        let opened_path = app
            .editor
            .active_buffer()
            .file_path
            .as_ref()
            .expect("gd should open file from diff target");
        assert!(
            opened_path.ends_with("sample.txt"),
            "expected sample.txt target, got {}",
            opened_path.display()
        );
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn gd_on_non_target_diff_line_falls_back_to_plugin_command() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));
        app.editor.active_buffer_mut().set_cursor_line_char(0, 0);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::RunPluginCommand {
                id: "lsp.goto_definition".to_string(),
            },
        )));

        // No jump target on this line, so the command falls through to the
        // symbol-index fallback (LSP plugin is disabled) — the buffer stays put
        // and the fallback reports one of its non-jump outcomes.
        assert!(app.editor.active_buffer().file_path.is_none());
        let msg = app.editor.message.as_deref().unwrap_or_default();
        assert!(
            msg == "Symbol index is building — try again in a moment"
                || msg == "No identifier under cursor"
                || msg.starts_with("No definition found for"),
            "unexpected message: {msg}"
        );
    }

    #[test]
    fn gd_on_search_results_line_opens_file_at_target() {
        let temp = tempdir().expect("temp dir");
        let file = temp.path().join("hello.txt");
        fs::write(&file, "alpha\nbeta\ngamma\n").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        let entries = vec![crate::input::action::SearchResultEntry {
            rel_path: "hello.txt".to_string(),
            line: 1,
            char_col: 2,
            excerpt: "beta".to_string(),
        }];
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenSearchResultsBuffer {
                query: "beta".to_string(),
                entries,
            },
        )));

        // header is 2 lines ("Global search: ..." + blank), so result line is at index 2
        app.editor.active_buffer_mut().set_cursor_line_char(2, 0);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::RunPluginCommand {
                id: "lsp.goto_definition".to_string(),
            },
        )));

        let opened_path = app
            .editor
            .active_buffer()
            .file_path
            .as_ref()
            .expect("gd should open the target file");
        assert!(
            opened_path.ends_with("hello.txt"),
            "expected hello.txt, got {}",
            opened_path.display()
        );
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn gr_on_search_results_line_opens_file_at_target() {
        let temp = tempdir().expect("temp dir");
        let file = temp.path().join("foo.rs");
        fs::write(&file, "fn one() {}\nfn two() {}\n").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        let entries = vec![crate::input::action::SearchResultEntry {
            rel_path: "foo.rs".to_string(),
            line: 1,
            char_col: 3,
            excerpt: "fn two() {}".to_string(),
        }];
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenSearchResultsBuffer {
                query: "fn".to_string(),
                entries,
            },
        )));

        app.editor.active_buffer_mut().set_cursor_line_char(2, 0);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::RunPluginCommand {
                id: "lsp.find_references".to_string(),
            },
        )));

        let opened_path = app
            .editor
            .active_buffer()
            .file_path
            .as_ref()
            .expect("gr should open the target file");
        assert!(
            opened_path.ends_with("foo.rs"),
            "expected foo.rs, got {}",
            opened_path.display()
        );
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn gd_on_search_results_header_falls_back_to_plugin() {
        let temp = tempdir().expect("temp dir");
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        let entries = vec![crate::input::action::SearchResultEntry {
            rel_path: "hello.txt".to_string(),
            line: 0,
            char_col: 0,
            excerpt: "x".to_string(),
        }];
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenSearchResultsBuffer {
                query: "x".to_string(),
                entries,
            },
        )));
        // Cursor on header line — no jump target there
        app.editor.active_buffer_mut().set_cursor_line_char(0, 0);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::RunPluginCommand {
                id: "lsp.goto_definition".to_string(),
            },
        )));

        // Active buffer should still be the scratch (no file opened). With the
        // LSP plugin disabled, `g d` now falls back to the symbol index: the
        // header word either misses or the index is still building.
        assert!(app.editor.active_buffer().file_path.is_none());
        let msg = app.editor.message.as_deref().unwrap_or_default();
        assert!(
            msg == "Symbol index is building — try again in a moment"
                || msg == "No definition found for 'Global'",
            "unexpected message: {msg}"
        );
    }

    #[test]
    fn plugin_output_opens_lsp_references_picker_for_multiple_locations() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("main.rs");
        fs::write(&file, "fn helper() {}\nfn main() { helper(); }\n").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.apply_plugin_outputs(vec![PluginOutput::OpenLspReferencesPicker {
            caller_label: "LSP: Find References".to_string(),
            locations: vec![
                LspPickerLocation {
                    path: file.clone(),
                    line: 0,
                    character_utf16: 3,
                },
                LspPickerLocation {
                    path: file.clone(),
                    line: 1,
                    character_utf16: 12,
                },
            ],
        }]);

        let palette = app
            .compositor
            .palette_mut()
            .expect("palette should be opened");
        assert_eq!(
            palette.mode,
            crate::ui::overlays::palette::PaletteMode::ReferencePicker
        );
        assert_eq!(palette.candidates.len(), 2);
        assert!(palette.candidates[0].label.contains("main.rs:1:4"));
    }

    #[test]
    fn plugin_output_opens_diagnostics_picker_with_message_preview() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("main.ts");
        fs::write(&file, "const broken = value;\n").expect("write file");
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.apply_plugin_outputs(vec![PluginOutput::OpenLspDiagnosticsPicker {
            caller_label: "LSP: Document Diagnostics".to_string(),
            diagnostics: vec![LspDiagnosticPickerEntry {
                path: file,
                line: 0,
                character_utf16: 6,
                label: "main.ts:1:7 error: broken".to_string(),
                detail_lines: vec![
                    "error: typescript[1005]: broken".to_string(),
                    "related: lib.ts:1:1: declared here".to_string(),
                ],
            }],
        }]);

        let palette = app.compositor.palette_mut().expect("diagnostics picker");
        assert_eq!(
            palette.mode,
            crate::ui::overlays::palette::PaletteMode::ReferencePicker
        );
        assert_eq!(palette.candidates.len(), 1);
        assert!(palette.candidates[0].label.contains("error: broken"));
    }

    #[test]
    fn symbol_index_goto_definition_opens_picker_ranked_by_proximity() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        fs::create_dir(temp.path().join("src")).expect("src dir");
        fs::create_dir(temp.path().join("other")).expect("other dir");
        fs::write(temp.path().join("src/near.rs"), "fn dup() {}\n").expect("write near");
        fs::write(temp.path().join("other/far.rs"), "fn dup() {}\n").expect("write far");
        let current = temp.path().join("src/current.rs");
        fs::write(&current, "fn main() { dup(); }\n").expect("write current");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&current.to_string_lossy());
        let mut app = App::new(editor, config, Some(temp.path()));
        // Cursor on the `dup` call site.
        app.editor.active_buffer_mut().set_cursor_line_char(0, 13);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            app.dispatch(Action::App(AppAction::Integration(
                IntegrationAction::RunPluginCommand {
                    id: "lsp.goto_definition".to_string(),
                },
            )));
            if app.compositor.palette_mut().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "picker never opened; message: {:?}",
                app.editor.message
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let palette = app.compositor.palette_mut().expect("palette");
        assert_eq!(
            palette.mode,
            crate::ui::overlays::palette::PaletteMode::ReferencePicker
        );
        assert_eq!(palette.candidates.len(), 2);
        // Same-directory hit ranks above the distant one.
        assert!(
            palette.candidates[0].label.contains("src/near.rs"),
            "unexpected first candidate: {}",
            palette.candidates[0].label
        );
        assert!(palette.candidates[1].label.contains("other/far.rs"));
        // Tags kind is surfaced in the label.
        assert!(palette.candidates[0].label.contains("[function]"));
    }

    #[test]
    fn open_smart_copy_opens_symbol_picker_with_candidates() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("main.rs");
        fs::write(&file, "struct User {}\n\nfn helper() {}\n").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&file.to_string_lossy());
        let mut app = App::new(editor, config, Some(temp.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenSmartCopy,
        )));

        let palette = app
            .compositor
            .palette_mut()
            .expect("palette should be opened");
        assert_eq!(
            palette.mode,
            crate::ui::overlays::palette::PaletteMode::SymbolPicker
        );
        assert!(palette.candidates.iter().any(|c| c.label.contains("User")));
        assert!(
            palette
                .candidates
                .iter()
                .any(|c| c.label.contains("helper"))
        );
        assert!(!palette.preview_lines.is_empty());
    }

    #[test]
    fn open_smart_copy_without_supported_sections_sets_empty_message() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("data.json");
        fs::write(&file, "{\"a\":1}\n").expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&file.to_string_lossy());
        let mut app = App::new(editor, config, Some(temp.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenSmartCopy,
        )));

        let palette = app
            .compositor
            .palette_mut()
            .expect("palette should be opened");
        assert_eq!(
            palette.mode,
            crate::ui::overlays::palette::PaletteMode::SymbolPicker
        );
        assert_eq!(palette.candidates.len(), 0);
        assert_eq!(
            app.editor.message.as_deref(),
            Some("No class/function/code block sections found in active document")
        );
    }

    #[test]
    fn normalize_smart_copy_text_deindents_to_first_line_baseline() {
        let raw = "    fn dispatch_app_buffer(&mut self, action: BufferAction) -> bool {\n        self.dispatch_app_flat(AppAction::Buffer(action))\n    }";
        let normalized = App::normalize_smart_copy_text(raw);
        assert_eq!(
            normalized,
            "fn dispatch_app_buffer(&mut self, action: BufferAction) -> bool {\n    self.dispatch_app_flat(AppAction::Buffer(action))\n}"
        );
    }

    #[test]
    fn smart_copy_extracts_markdown_fenced_code_block_payload() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("README.md");
        fs::write(
            &file,
            "# Notes\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n",
        )
        .expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&file.to_string_lossy());
        let app = App::new(editor, config, Some(temp.path()));

        let entries = app.extract_smart_copy_entries();
        let code_block = entries
            .iter()
            .find(|entry| entry.label.contains("code block (rust) [code_block]"))
            .expect("markdown fenced code block candidate should be present");

        assert_eq!(
            code_block.copy_text,
            "```rust\nfn main() {\n    println!(\"hi\");\n}\n```"
        );
        assert!(
            code_block
                .preview_lines
                .first()
                .is_some_and(|line| line.contains("```rust"))
        );
        assert!(
            code_block
                .preview_lines
                .last()
                .is_some_and(|line| line.trim_end().ends_with("```"))
        );
    }

    #[test]
    fn navigation_open_file_at_lsp_location_uses_utf16_column() {
        let temp = tempdir().expect("temp dir");
        fs::create_dir(temp.path().join(".git")).expect("git dir");
        let file = temp.path().join("emoji.rs");
        let line = "let value = \"a😀b\";";
        fs::write(&file, format!("{line}\n")).expect("write file");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        let byte_to_b = line.find('b').expect("contains b");
        let character_utf16 = line[..byte_to_b].encode_utf16().count();
        let expected_char_col = line[..byte_to_b].chars().count();

        app.dispatch(Action::App(AppAction::Navigation(
            NavigationAction::OpenFileAtLspLocation {
                path: file.clone(),
                line: 0,
                character_utf16,
            },
        )));

        let active_path = app
            .editor
            .active_buffer()
            .file_path
            .as_ref()
            .expect("opened file path");
        let expected_path = fs::canonicalize(&file).expect("canonical path");
        let active_path_canonical =
            fs::canonicalize(active_path).unwrap_or_else(|_| active_path.clone());
        assert_eq!(active_path_canonical, expected_path);
        assert_eq!(app.editor.active_buffer().cursor_line(), 0);
        assert_eq!(app.editor.active_buffer().cursor_col(), expected_char_col);
    }

    #[test]
    fn refresh_in_editor_diff_view_updates_content_after_file_change() {
        let (repo, file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));
        assert!(
            !app.editor
                .active_buffer()
                .rope
                .to_string()
                .contains("+line3"),
            "precondition: line3 should not be present before refresh"
        );

        fs::write(&file, "line1\nline2\nline3\n").expect("write second change");
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::RefreshInEditorDiffView,
        )));

        assert!(
            app.editor
                .active_buffer()
                .rope
                .to_string()
                .contains("+line3"),
            "expected refreshed diff to include +line3"
        );
    }

    #[test]
    fn contextual_r_refresh_shortcut_is_only_available_in_diff_buffer() {
        let (repo, _file) = repo_with_modified_file();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.path()));

        let no_action = app
            .resolve_contextual_key_action(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(no_action, None);

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::OpenInEditorDiffView,
        )));
        let action = app
            .resolve_contextual_key_action(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(
            action,
            Some(Action::App(AppAction::Workspace(
                WorkspaceAction::RefreshInEditorDiffView,
            )))
        );
    }

    #[test]
    fn markdown_link_candidates_rank_prefix_and_fuzzy_matches() {
        let file_list = vec!["123.md".to_string(), "345.md".to_string()];
        let project_root = Path::new("/tmp/repo");
        let doc_path = project_root.join("note.md");

        let all = ranked_markdown_link_candidates(&file_list, project_root, &doc_path, "./", 50);
        assert_eq!(all[0], "123.md");
        assert_eq!(all[1], "345.md");

        let fuzzy = ranked_markdown_link_candidates(&file_list, project_root, &doc_path, "./5", 50);
        assert_eq!(fuzzy[0], "345.md");
        assert_eq!(fuzzy[1], "123.md");
    }

    #[test]
    fn open_project_root_picker_opens_project_root_popup() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        assert!(!app.compositor.has_project_root_popup());

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::OpenProjectRootPicker,
        )));

        assert!(app.compositor.has_project_root_popup());
    }

    #[test]
    fn open_recent_project_picker_opens_recent_project_popup() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        assert!(!app.compositor.has_recent_project_popup());

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::OpenRecentProjectPicker,
        )));

        assert!(app.compositor.has_recent_project_popup());
    }

    #[test]
    fn open_save_as_popup_opens_overlay() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        assert!(!app.compositor.has_save_as_popup());

        app.dispatch(Action::App(AppAction::Buffer(
            BufferAction::OpenSaveBufferAsPopup,
        )));

        assert!(app.compositor.has_save_as_popup());
    }

    #[test]
    fn save_as_popup_default_for_scratch_is_project_root() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        app.dispatch(Action::App(AppAction::Buffer(
            BufferAction::OpenSaveBufferAsPopup,
        )));
        let expected = app.project_root.to_string_lossy().to_string();
        assert_eq!(
            app.compositor.save_as_popup_input(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn save_as_popup_default_for_file_is_current_file_path() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let file = temp.path().join("note.txt");
        fs::write(&file, "hello").unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&file.to_string_lossy());
        let mut app = App::new(editor, config, Some(file.as_path()));
        app.dispatch(Action::App(AppAction::Buffer(
            BufferAction::OpenSaveBufferAsPopup,
        )));

        let result = app.compositor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &app.registry,
            &app.editor.language_registry,
            &app.config,
            &app.key_state,
        );

        match result {
            EventResult::Action(Action::App(AppAction::Buffer(BufferAction::SaveBufferAs(
                path,
            )))) => {
                assert_eq!(path, file.to_string_lossy().to_string());
            }
            _ => panic!("expected SaveBufferAs action"),
        }
    }

    #[test]
    fn save_buffer_as_relative_path_resolves_from_project_root() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        app.editor.active_buffer_mut().insert_text("saved text");
        app.editor.active_buffer_mut().dirty = true;

        app.dispatch(Action::App(AppAction::Buffer(BufferAction::SaveBufferAs(
            "notes/today.md".to_string(),
        ))));

        let expected = temp.path().join("notes").join("today.md");
        let expected_canonical = fs::canonicalize(&expected).unwrap();
        assert_eq!(fs::read_to_string(&expected).unwrap(), "saved text");
        assert_eq!(
            app.editor.active_buffer().file_path.as_ref(),
            Some(&expected_canonical)
        );
        assert!(!app.editor.active_buffer().dirty);
    }

    #[test]
    fn format_before_save_applies_edit_then_writes_once() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "ugly\n").unwrap();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let editor = Editor::open(&path.to_string_lossy());
        let mut app = App::new(editor, config, Some(&path));
        let document = app.editor.active_buffer();
        let context = crate::core::lsp_types::LspRequestContext::document(
            crate::command::lsp::path_to_file_uri(document.file_path.as_ref().unwrap()).unwrap(),
            document.version,
        );
        app.pending_lsp_save = Some(PendingLspSave {
            document_id: document.id,
            path: document.file_path.clone().unwrap(),
            context: context.clone(),
        });
        let edit = crate::core::lsp_types::LspWorkspaceEdit {
            document_changes: vec![crate::core::lsp_types::LspDocumentChange::TextDocumentEdit(
                crate::core::lsp_types::LspTextDocumentEdit {
                    text_document: crate::core::lsp_types::LspVersionedTextDocumentIdentifier {
                        uri: context.uri.clone().unwrap(),
                        version: None,
                        editor_generation: None,
                    },
                    edits: vec![crate::core::lsp_types::LspTextEdit {
                        range: LspRange {
                            start: crate::core::lsp_types::LspPosition {
                                line: 0,
                                character_utf16: 0,
                            },
                            end: crate::core::lsp_types::LspPosition {
                                line: 0,
                                character_utf16: 4,
                            },
                        },
                        new_text: "pretty".to_string(),
                    }],
                },
            )],
        };
        app.finish_lsp_format_before_save(context.clone(), Some(edit.clone()), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "pretty\n");
        assert!(!app.editor.active_buffer().dirty);

        fs::write(&path, "sentinel\n").unwrap();
        app.finish_lsp_format_before_save(context, Some(edit), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "sentinel\n");
    }

    #[test]
    fn format_before_save_failure_still_writes_unformatted_buffer() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "disk\n").unwrap();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().insert_text_at(0, "memory ");
        let mut app = App::new(editor, config, Some(&path));
        let document = app.editor.active_buffer();
        let context = crate::core::lsp_types::LspRequestContext::document(
            crate::command::lsp::path_to_file_uri(document.file_path.as_ref().unwrap()).unwrap(),
            document.version,
        );
        app.pending_lsp_save = Some(PendingLspSave {
            document_id: document.id,
            path: document.file_path.clone().unwrap(),
            context: context.clone(),
        });
        app.finish_lsp_format_before_save(context, None, Some("timed out".to_string()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "memory disk\n");
        assert!(!app.editor.active_buffer().dirty);
        assert!(app.editor.message.as_deref().unwrap().contains("timed out"));
    }

    #[test]
    fn project_root_change_cancels_format_before_save_and_ignores_late_output() {
        let temp = tempdir().unwrap();
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        let path = repo_a.join("main.ts");
        fs::write(&path, "disk\n").unwrap();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().insert_text_at(0, "memory ");
        let mut app = App::new(editor, config, Some(&path));
        let document = app.editor.active_buffer();
        let context = crate::core::lsp_types::LspRequestContext::document(
            crate::command::lsp::path_to_file_uri(document.file_path.as_ref().unwrap()).unwrap(),
            document.version,
        );
        app.pending_lsp_save = Some(PendingLspSave {
            document_id: document.id,
            path: document.file_path.clone().unwrap(),
            context: context.clone(),
        });

        app.apply_project_root_change(fs::canonicalize(&repo_b).unwrap());
        assert!(app.pending_lsp_save.is_none());
        app.finish_lsp_format_before_save(context, None, None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "disk\n");
        assert!(app.editor.active_buffer().dirty);
    }

    #[test]
    fn normal_quit_waits_for_format_before_save_but_force_quit_does_not() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "disk\n").unwrap();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.active_buffer_mut().insert_text_at(0, "memory ");
        let mut app = App::new(editor, config, Some(&path));
        let document = app.editor.active_buffer();
        let context = crate::core::lsp_types::LspRequestContext::document(
            crate::command::lsp::path_to_file_uri(document.file_path.as_ref().unwrap()).unwrap(),
            document.version,
        );
        app.pending_lsp_save = Some(PendingLspSave {
            document_id: document.id,
            path: document.file_path.clone().unwrap(),
            context: context.clone(),
        });

        assert!(!app.dispatch(Action::App(AppAction::Lifecycle(LifecycleAction::Quit,))));
        assert_eq!(fs::read_to_string(&path).unwrap(), "disk\n");
        assert_eq!(
            app.editor.message.as_deref(),
            Some("Format/save pending; wait or force quit")
        );

        app.finish_lsp_format_before_save(context, None, Some("timed out".to_string()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "memory disk\n");
        assert!(app.dispatch(Action::App(AppAction::Lifecycle(
            LifecycleAction::ForceQuit,
        ))));
    }

    #[test]
    fn normal_quit_refuses_dirty_inactive_workspace_edit_buffer() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let active_path = temp.path().join("active.ts");
        let edited_path = temp.path().join("workspace-edit.ts");
        fs::write(&active_path, "clean\n").unwrap();
        fs::write(&edited_path, "before\n").unwrap();
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut editor = Editor::open(&active_path.to_string_lossy());
        let edited_id = editor.ensure_file_buffer(&edited_path);
        editor
            .buffer_by_id_mut(edited_id)
            .unwrap()
            .insert_text_at(0, "changed ");
        let mut app = App::new(editor, config, Some(&active_path));

        assert!(!app.dispatch(Action::App(AppAction::Lifecycle(LifecycleAction::Quit,))));
        let message = app.editor.message.as_deref().unwrap();
        assert!(message.contains("1 unsaved buffer"));
        assert!(message.contains("workspace-edit.ts"));
        assert_eq!(fs::read_to_string(&edited_path).unwrap(), "before\n");
        assert!(app.dispatch(Action::App(AppAction::Lifecycle(
            LifecycleAction::ForceQuit,
        ))));
    }

    #[test]
    fn change_project_root_updates_root_scoped_state_and_closes_explorers() {
        let temp = tempdir().unwrap();
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        fs::write(repo_a.join("a.txt"), "a").unwrap();
        fs::write(repo_b.join("b.txt"), "b").unwrap();
        let repo_b_file = repo_b.join("b.txt");
        let expected_root = fs::canonicalize(&repo_b).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        config.performance.file_index.mode = FileIndexMode::Eager;
        let mut app = App::new(Editor::new(), config, Some(repo_a.as_path()));
        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::OpenProjectRootPicker,
        )));
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::ToggleExplorer,
        )));
        assert!(app.compositor.has_project_root_popup());
        assert!(app.compositor.has_explorer());

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::ChangeProjectRoot(repo_b_file.to_string_lossy().to_string()),
        )));

        assert_eq!(app.project_root, expected_root);
        assert!(!app.compositor.has_project_root_popup());
        assert!(!app.compositor.has_explorer_popup());
        assert!(!app.compositor.has_explorer());
        assert!(app.file_list.contains(&"b.txt".to_string()));
        assert!(!app.file_list.contains(&"a.txt".to_string()));
        assert!(
            app.editor
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("Project root changed to"))
        );
    }

    #[test]
    fn toggle_changed_files_sidebar_opens_and_closes_same_mode() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        fs::write(temp.path().join("changed.txt"), "content").unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));
        app.git_status_cache
            .insert("changed.txt".to_string(), GitFileStatus::Modified);

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::ToggleChangedFilesSidebar,
        )));
        assert!(app.compositor.has_explorer());
        {
            let explorer = app
                .compositor
                .explorer_mut()
                .expect("changed-files sidebar should open");
            assert!(explorer.is_changed_only());
            assert_eq!(explorer.current_dir(), app.project_root.as_path());
        }

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::ToggleChangedFilesSidebar,
        )));
        assert!(!app.compositor.has_explorer());
    }

    #[test]
    fn toggle_changed_files_sidebar_replaces_normal_explorer() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(temp.path()));

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::ToggleExplorer,
        )));
        assert!(app.compositor.has_explorer());
        {
            let explorer = app
                .compositor
                .explorer_mut()
                .expect("regular explorer should open");
            assert!(!explorer.is_changed_only());
        }

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::ToggleChangedFilesSidebar,
        )));
        assert!(app.compositor.has_explorer());
        {
            let explorer = app
                .compositor
                .explorer_mut()
                .expect("changed-files sidebar should replace explorer");
            assert!(explorer.is_changed_only());
        }
    }

    #[test]
    fn lazy_root_change_restarts_file_index_prefetch() {
        let temp = tempdir().unwrap();
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        fs::write(repo_a.join("a.txt"), "a").unwrap();
        fs::write(repo_b.join("b.txt"), "b").unwrap();
        let repo_b_file = repo_b.join("b.txt");
        let expected_root = fs::canonicalize(&repo_b).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        config.performance.file_index.mode = FileIndexMode::Lazy;
        let mut app = App::new(Editor::new(), config, Some(repo_a.as_path()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.file_index_loading && std::time::Instant::now() < deadline {
            app.poll_file_index_runtime();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.file_index_requested_for_root);
        assert!(app.file_list.contains(&"a.txt".to_string()));

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::ChangeProjectRoot(repo_b_file.to_string_lossy().to_string()),
        )));

        assert_eq!(app.project_root, expected_root);
        assert!(app.file_index_requested_for_root);
        assert!(!app.file_list.contains(&"a.txt".to_string()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.file_index_loading && std::time::Instant::now() < deadline {
            app.poll_file_index_runtime();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!app.file_index_loading);
        assert!(app.file_list.contains(&"b.txt".to_string()));
    }

    #[test]
    fn git_index_root_change_restarts_prefetch() {
        let temp = tempdir().unwrap();
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        fs::write(repo_a.join("a.txt"), "a").unwrap();
        fs::write(repo_b.join("b.txt"), "b").unwrap();
        let repo_b_file = repo_b.join("b.txt");
        let expected_root = fs::canonicalize(&repo_b).unwrap();

        run_git(repo_a.as_path(), &["init"]);
        run_git(repo_a.as_path(), &["config", "user.name", "gargo-test"]);
        run_git(
            repo_a.as_path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        run_git(repo_a.as_path(), &["add", "a.txt"]);
        run_git(repo_a.as_path(), &["commit", "-m", "init-a"]);
        run_git(repo_a.as_path(), &["branch", "feature/a"]);

        run_git(repo_b.as_path(), &["init"]);
        run_git(repo_b.as_path(), &["config", "user.name", "gargo-test"]);
        run_git(
            repo_b.as_path(),
            &["config", "user.email", "gargo-test@example.com"],
        );
        run_git(repo_b.as_path(), &["add", "b.txt"]);
        run_git(repo_b.as_path(), &["commit", "-m", "init-b"]);
        run_git(repo_b.as_path(), &["branch", "feature/b"]);

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo_a.as_path()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_git_index_runtime();
            if app
                .git_index_snapshot
                .branches
                .iter()
                .any(|entry| entry.name == "feature/a")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for feature/a branch"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::ChangeProjectRoot(repo_b_file.to_string_lossy().to_string()),
        )));

        assert_eq!(app.project_root, expected_root);
        assert!(app.git_index_requested_for_root);
        assert!(
            !app.git_index_snapshot
                .branches
                .iter()
                .any(|entry| entry.name == "feature/a")
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_git_index_runtime();
            if app
                .git_index_snapshot
                .branches
                .iter()
                .any(|entry| entry.name == "feature/b")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for feature/b branch"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn switch_to_recent_project_changes_root_and_closes_recent_popup() {
        let temp = tempdir().unwrap();
        let repo_a = temp.path().join("repo_a");
        let repo_b = temp.path().join("repo_b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        let expected_root = fs::canonicalize(&repo_b).unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo_a.as_path()));

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::OpenRecentProjectPicker,
        )));
        assert!(app.compositor.has_recent_project_popup());

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::SwitchToRecentProject(repo_b.to_string_lossy().to_string()),
        )));

        assert_eq!(app.project_root, expected_root);
        assert!(!app.compositor.has_recent_project_popup());
        assert!(
            app.editor
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("Project root changed to"))
        );
    }

    #[test]
    fn change_project_root_invalid_path_keeps_existing_root() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let missing = temp.path().join("missing").join("nope");

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(Editor::new(), config, Some(repo.as_path()));
        let original_root = app.project_root.clone();

        app.dispatch(Action::App(AppAction::Project(
            ProjectAction::ChangeProjectRoot(missing.to_string_lossy().to_string()),
        )));

        assert_eq!(app.project_root, original_root);
        assert!(
            app.editor
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("Change project root failed"))
        );
    }

    #[test]
    fn markdown_link_candidates_are_relative_to_current_document_directory() {
        let file_list = vec!["README.md".to_string(), "docs/guide.md".to_string()];
        let project_root = Path::new("/tmp/repo");
        let doc_path = project_root.join("docs").join("notes").join("current.md");

        let ranked = ranked_markdown_link_candidates(&file_list, project_root, &doc_path, "", 50);
        assert!(ranked.contains(&"../../README.md".to_string()));
        assert!(ranked.contains(&"../guide.md".to_string()));
    }

    #[test]
    fn markdown_link_completion_is_a_language_scoped_fallback() {
        let temp = tempdir().unwrap();
        let guide = temp.path().join("guide.md");
        fs::write(&guide, "# Guide\n").unwrap();

        let make_app = |extension: &str| {
            let path = temp.path().join(format!("note.{extension}"));
            fs::write(&path, "[x](gui").unwrap();
            let mut editor = Editor::open(&path.to_string_lossy());
            editor.mode = mode::Mode::Insert;
            let end = editor.active_buffer().rope.len_chars();
            editor.active_buffer_mut().set_cursor(end);
            let mut config = Config::default();
            config.plugins.enabled.clear();
            let mut app = App::new(editor, config, Some(temp.path()));
            app.file_list = vec!["guide.md".to_string()];
            app.refresh_markdown_link_hover();
            app
        };

        let registry = CommandRegistry::new();
        let lang_registry = crate::syntax::language::LanguageRegistry::new();
        let config = Config::default();
        let key_state = KeyState::Normal;
        let mut markdown = make_app("md");
        assert!(matches!(
            markdown.compositor.handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &registry,
                &lang_registry,
                &config,
                &key_state,
            ),
            EventResult::Action(Action::App(AppAction::Integration(
                IntegrationAction::ApplyMarkdownLinkCompletion { .. }
            )))
        ));

        let mut typescript = make_app("ts");
        assert!(matches!(
            typescript.compositor.handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &registry,
                &lang_registry,
                &config,
                &key_state,
            ),
            EventResult::Ignored
        ));
    }

    #[test]
    fn apply_markdown_link_completion_replaces_only_path_fragment_and_keeps_insert_mode() {
        let temp = tempdir().unwrap();
        let doc_path = temp.path().join("note.md");
        fs::write(&doc_path, "[x](./5").unwrap();

        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut editor = Editor::open(&doc_path.to_string_lossy());
        editor.mode = mode::Mode::Insert;
        let end = editor.active_buffer().rope.len_chars();
        editor.active_buffer_mut().cursors[0] = end;

        let mut app = App::new(editor, config, Some(temp.path()));
        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyMarkdownLinkCompletion {
                candidate: "345.md".to_string(),
            },
        )));

        assert_eq!(app.editor.active_buffer().rope.to_string(), "[x](345.md");
        assert_eq!(app.editor.mode, mode::Mode::Insert);
        assert_eq!(
            app.editor.active_buffer().cursors[0],
            "[x](345.md".chars().count()
        );
    }

    fn completion_item(insert_text: &str) -> LspCompletionItem {
        LspCompletionItem {
            label: insert_text.to_string(),
            insert_text: Some(insert_text.to_string()),
            ..LspCompletionItem::default()
        }
    }

    fn completion_context(app: &mut App) -> LspCompletionContext {
        let document = app.editor.active_buffer_mut();
        if document.file_path.is_none() {
            // An unknown extension keeps the LSP plugin inert while giving the
            // integration action a real, comparable document URI.
            document.file_path = Some(PathBuf::from("/tmp/gargo-completion-test.unknown"));
        }
        let (line, character_utf16) = document.cursor_position_utf16();
        LspCompletionContext {
            uri: crate::command::lsp::path_to_file_uri(
                document.file_path.as_deref().expect("completion test path"),
            )
            .expect("completion test URI"),
            generation: document.version,
            line,
            character_utf16,
        }
    }

    #[test]
    fn modal_palette_notifies_plugin_and_late_completion_stays_closed() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "ans").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        editor.mode = mode::Mode::Insert;
        editor.active_buffer_mut().set_cursor(3);
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(editor, config, Some(temp.path()));
        let context = completion_context(&mut app);
        let item = completion_item("answer");
        let closed_contexts = Arc::new(Mutex::new(Vec::new()));
        app.plugin_host = PluginHost::new(vec![Box::new(DismissAwareLateCompletionPlugin {
            pending: Some((context.clone(), vec![item.clone()])),
            closed_contexts: Arc::clone(&closed_contexts),
        })]);

        app.apply_plugin_outputs(vec![PluginOutput::ShowLspCompletions {
            context: context.clone(),
            items: vec![item],
        }]);
        assert!(app.compositor.is_lsp_completion_active());

        app.push_palette(Palette::new_symbol_picker(Vec::new()));
        assert!(!app.compositor.is_lsp_completion_active());
        assert_eq!(closed_contexts.lock().unwrap().as_slice(), &[context]);

        app.compositor.pop_palette();
        app.poll_plugins();
        assert!(
            !app.compositor.is_lsp_completion_active(),
            "a completion delivered after the modal palette closes must stay hidden"
        );
    }

    fn lsp_range(
        start_line: usize,
        start_utf16: usize,
        end_line: usize,
        end_utf16: usize,
    ) -> LspRange {
        LspRange {
            start: crate::core::lsp_types::LspPosition {
                line: start_line,
                character_utf16: start_utf16,
            },
            end: crate::core::lsp_types::LspPosition {
                line: end_line,
                character_utf16: end_utf16,
            },
        }
    }

    fn workspace_text_document_edit(
        path: &Path,
        version: Option<i64>,
        edits: Vec<LspTextEdit>,
    ) -> LspWorkspaceEdit {
        LspWorkspaceEdit {
            document_changes: vec![LspDocumentChange::TextDocumentEdit(LspTextDocumentEdit {
                text_document: LspVersionedTextDocumentIdentifier {
                    uri: crate::command::lsp::path_to_file_uri(path).unwrap(),
                    version,
                    editor_generation: None,
                },
                edits,
            })],
        }
    }

    #[test]
    fn workspace_edit_applies_descending_utf16_edits_as_one_undo_step() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        let original = "a😀old\nsecond old\n";
        fs::write(&path, original).unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let doc_id = editor.active_buffer().id;
        let edit = workspace_text_document_edit(
            &path,
            None,
            vec![
                LspTextEdit {
                    // `a` is one UTF-16 unit and 😀 is two, so `old` is 3..6.
                    range: lsp_range(0, 3, 0, 6),
                    new_text: "new".to_string(),
                },
                LspTextEdit {
                    range: lsp_range(1, 7, 1, 10),
                    new_text: "updated".to_string(),
                },
            ],
        );

        let changed = apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &edit).unwrap();
        assert_eq!(changed, [doc_id]);
        assert_eq!(
            editor.active_buffer().rope.to_string(),
            "a😀new\nsecond updated\n"
        );
        assert!(editor.active_buffer().dirty);
        assert!(editor.active_buffer_mut().undo());
        assert_eq!(editor.active_buffer().rope.to_string(), original);
        assert!(
            !editor.active_buffer_mut().undo(),
            "edits must share one undo step"
        );
    }

    #[test]
    fn workspace_edit_loads_unopened_file_as_dirty_buffer_without_writing_disk() {
        let temp = tempdir().unwrap();
        let active = temp.path().join("active.ts");
        let target = temp.path().join("target.ts");
        fs::write(&active, "active\n").unwrap();
        fs::write(&target, "old\n").unwrap();
        let mut editor = Editor::open(&active.to_string_lossy());
        let edit = workspace_text_document_edit(
            &target,
            None,
            vec![LspTextEdit {
                range: lsp_range(0, 0, 0, 3),
                new_text: "new".to_string(),
            }],
        );

        let changed = apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &edit).unwrap();
        assert_eq!(changed.len(), 1);
        let target_buffer = editor
            .buffer_by_path(&target)
            .expect("loaded target buffer");
        assert_eq!(target_buffer.rope.to_string(), "new\n");
        assert!(target_buffer.dirty);
        assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
        assert_eq!(
            editor.active_buffer().file_path.as_deref(),
            Some(active.as_path())
        );
    }

    #[test]
    fn workspace_edit_rejects_overlap_and_unverifiable_version_without_mutation() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "abcdef\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let overlap = workspace_text_document_edit(
            &path,
            None,
            vec![
                LspTextEdit {
                    range: lsp_range(0, 0, 0, 3),
                    new_text: "x".to_string(),
                },
                LspTextEdit {
                    range: lsp_range(0, 2, 0, 5),
                    new_text: "y".to_string(),
                },
            ],
        );
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &overlap)
            .expect_err("overlap must fail");
        assert!(error.contains("overlapping"));
        assert_eq!(editor.active_buffer().rope.to_string(), "abcdef\n");

        let versioned = workspace_text_document_edit(
            &path,
            Some(editor.active_buffer().version as i64 + 1),
            vec![LspTextEdit {
                range: lsp_range(0, 0, 0, 1),
                new_text: "z".to_string(),
            }],
        );
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &versioned)
            .expect_err("an unverifiable wire version must fail safely");
        assert!(error.contains("versioned workspace edit cannot be safely validated"));
        assert_eq!(editor.active_buffer().rope.to_string(), "abcdef\n");
    }

    #[test]
    fn workspace_edit_accepts_mapped_wire_version_and_rejects_stale_generation_atomically() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "old\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());
        let generation = editor.active_buffer().version;
        let mut edit = workspace_text_document_edit(
            &path,
            Some(41),
            vec![LspTextEdit {
                range: lsp_range(0, 0, 0, 3),
                new_text: "new".to_string(),
            }],
        );
        let LspDocumentChange::TextDocumentEdit(document_edit) = &mut edit.document_changes[0]
        else {
            unreachable!();
        };
        document_edit.text_document.editor_generation = Some(generation);
        apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &edit).unwrap();
        assert_eq!(editor.active_buffer().rope.to_string(), "new\n");

        let before = editor.active_buffer().rope.to_string();
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, temp.path(), &edit)
            .expect_err("the same edit must become stale after the first mutation");
        assert!(error.contains("stale"));
        assert_eq!(editor.active_buffer().rope.to_string(), before);
    }

    #[test]
    fn workspace_edit_rejects_invalid_utf16_outside_targets_and_resource_ops() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let path = root.join("main.ts");
        let outside = temp.path().join("outside.ts");
        fs::write(&path, "😀x\n").unwrap();
        fs::write(&outside, "outside\n").unwrap();
        let mut editor = Editor::open(&path.to_string_lossy());

        let invalid_utf16 = workspace_text_document_edit(
            &path,
            None,
            vec![LspTextEdit {
                // UTF-16 column 1 bisects the surrogate pair for 😀.
                range: lsp_range(0, 1, 0, 2),
                new_text: "bad".to_string(),
            }],
        );
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, &root, &invalid_utf16)
            .expect_err("split surrogate must fail");
        assert!(error.contains("invalid UTF-16"));

        let outside_edit = workspace_text_document_edit(
            &outside,
            None,
            vec![LspTextEdit {
                range: lsp_range(0, 0, 0, 1),
                new_text: "x".to_string(),
            }],
        );
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, &root, &outside_edit)
            .expect_err("outside edit must fail");
        assert!(error.contains("outside the workspace"));

        let create = LspWorkspaceEdit {
            document_changes: vec![LspDocumentChange::CreateFile {
                uri: crate::command::lsp::path_to_file_uri(&root.join("created.ts")).unwrap(),
            }],
        };
        let error = apply_lsp_workspace_edit_to_editor(&mut editor, &root, &create)
            .expect_err("resource create must fail");
        assert!(error.contains("resource create is not supported"));
        assert!(!root.join("created.ts").exists());
        assert_eq!(editor.active_buffer().rope.to_string(), "😀x\n");
    }

    #[test]
    fn apply_lsp_completion_replaces_the_default_word_range() {
        let mut app = test_app_with_text("hel");
        app.editor.active_buffer_mut().set_cursor(3);
        let context = completion_context(&mut app);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(completion_item("hello")),
            },
        )));

        assert_eq!(app.editor.active_buffer().rope.to_string(), "hello");
        assert_eq!(app.editor.active_buffer().cursor(), 5);
    }

    #[test]
    fn lsp_completion_accept_rejects_changed_cursor_context() {
        let mut app = test_app_with_text("hel");
        app.editor.active_buffer_mut().set_cursor(3);
        let context = completion_context(&mut app);

        app.apply_plugin_outputs(vec![PluginOutput::ShowLspCompletions {
            context: context.clone(),
            items: vec![completion_item("hello")],
        }]);
        assert!(app.compositor.is_lsp_completion_active());

        // Cursor movement does not increment the document version, so the
        // acceptance path must independently validate the UTF-16 position.
        app.editor.active_buffer_mut().set_cursor(2);
        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(completion_item("hello")),
            },
        )));

        assert_eq!(app.editor.active_buffer().rope.to_string(), "hel");
        assert_eq!(app.editor.active_buffer().cursor(), 2);
        assert_eq!(
            app.editor.message.as_deref(),
            Some("Discarded stale LSP completion")
        );
        assert!(!app.compositor.is_lsp_completion_active());
    }

    #[test]
    fn lsp_documentation_outputs_are_uri_and_generation_gated() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(editor, config, Some(temp.path()));
        let uri = crate::command::lsp::path_to_file_uri(&path).unwrap();
        let generation = app.editor.active_buffer().version;

        app.apply_plugin_outputs(vec![PluginOutput::ShowLspHover {
            uri: uri.clone(),
            generation: generation + 1,
            contents: "stale".into(),
        }]);
        assert!(!app.compositor.is_lsp_documentation_active());

        app.apply_plugin_outputs(vec![PluginOutput::ShowLspHover {
            uri,
            generation,
            contents: "current".into(),
        }]);
        assert!(app.compositor.is_lsp_documentation_active());

        app.emit_plugin_event(PluginEvent::BufferChanged {
            doc_id: app.editor.active_buffer().id,
        });
        assert!(!app.compositor.is_lsp_documentation_active());
    }

    #[test]
    fn lsp_inlay_hints_are_uri_and_generation_gated_and_clearable() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = answer;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(editor, config, Some(temp.path()));
        let uri = crate::command::lsp::path_to_file_uri(&path).unwrap();
        let generation = app.editor.active_buffer().version;
        let hint = crate::core::lsp_types::LspInlayHint {
            position: crate::core::lsp_types::LspPosition {
                line: 0,
                character_utf16: 11,
            },
            label: ": number".to_string(),
            kind: Some(1),
            tooltip: None,
            padding_left: true,
            padding_right: false,
        };

        app.apply_plugin_outputs(vec![PluginOutput::SetLspInlayHints {
            uri: uri.clone(),
            generation: generation + 1,
            hints: vec![hint.clone()],
        }]);
        assert!(app.editor.active_buffer().lsp_inlay_hints.is_empty());

        app.apply_plugin_outputs(vec![PluginOutput::SetLspInlayHints {
            uri: uri.clone(),
            generation,
            hints: vec![hint],
        }]);
        assert_eq!(app.editor.active_buffer().lsp_inlay_hints.len(), 1);

        app.apply_plugin_outputs(vec![PluginOutput::ClearLspInlayHints { uri }]);
        assert!(app.editor.active_buffer().lsp_inlay_hints.is_empty());
    }

    #[test]
    fn lsp_document_highlights_are_uri_generation_position_gated_and_clearable() {
        use crate::core::lsp_types::{
            LspDocumentHighlight, LspDocumentHighlightKind, LspRequestContext,
        };

        let temp = tempdir().unwrap();
        let path = temp.path().join("main.ts");
        fs::write(&path, "const value = value;\n").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(editor, config, Some(temp.path()));
        let uri = crate::command::lsp::path_to_file_uri(&path).unwrap();
        let generation = app.editor.active_buffer().version;
        let highlight = LspDocumentHighlight {
            range: lsp_range(0, 6, 0, 11),
            kind: LspDocumentHighlightKind::Read,
        };

        app.apply_plugin_outputs(vec![PluginOutput::SetLspDocumentHighlights {
            context: LspRequestContext::document_position(uri.clone(), generation + 1, 0, 0),
            highlights: vec![highlight],
        }]);
        assert!(
            app.editor
                .active_buffer()
                .lsp_document_highlights
                .is_empty()
        );

        app.apply_plugin_outputs(vec![PluginOutput::SetLspDocumentHighlights {
            context: LspRequestContext::document_position(uri.clone(), generation, 0, 1),
            highlights: vec![highlight],
        }]);
        assert!(
            app.editor
                .active_buffer()
                .lsp_document_highlights
                .is_empty()
        );

        app.apply_plugin_outputs(vec![PluginOutput::SetLspDocumentHighlights {
            context: LspRequestContext::document_position(uri.clone(), generation, 0, 0),
            highlights: vec![highlight],
        }]);
        assert_eq!(
            app.editor.active_buffer().lsp_document_highlights,
            [highlight]
        );

        app.apply_plugin_outputs(vec![PluginOutput::ClearLspDocumentHighlights { uri }]);
        assert!(
            app.editor
                .active_buffer()
                .lsp_document_highlights
                .is_empty()
        );
    }

    #[test]
    fn signature_help_survives_argument_typing_and_closes_after_call() {
        use crate::core::lsp_types::{LspSignatureHelp, LspSignatureInformation};

        let temp = tempdir().unwrap();
        let path = temp.path().join("main.rs");
        fs::write(&path, "call(").unwrap();
        let editor = Editor::open(&path.to_string_lossy());
        let mut config = Config::default();
        config.plugins.enabled.clear();
        let mut app = App::new(editor, config, Some(temp.path()));
        let uri = crate::command::lsp::path_to_file_uri(&path).unwrap();
        let generation = app.editor.active_buffer().version;

        app.apply_plugin_outputs(vec![PluginOutput::ShowLspSignatureHelp {
            uri,
            generation,
            signature_help: LspSignatureHelp {
                signatures: vec![LspSignatureInformation {
                    label: "call(value)".to_string(),
                    documentation: None,
                    parameters: Vec::new(),
                    active_parameter: Some(0),
                }],
                active_signature: Some(0),
                active_parameter: Some(0),
            },
        }]);
        assert!(app.compositor.is_lsp_documentation_active());

        app.editor.active_buffer_mut().insert_char('x');
        app.emit_plugin_event(PluginEvent::BufferChanged {
            doc_id: app.editor.active_buffer().id,
        });
        assert!(app.compositor.is_lsp_documentation_active());

        app.editor.active_buffer_mut().insert_char(')');
        app.emit_plugin_event(PluginEvent::BufferChanged {
            doc_id: app.editor.active_buffer().id,
        });
        assert!(!app.compositor.is_lsp_documentation_active());
    }

    #[test]
    fn apply_lsp_completion_replaces_the_word_suffix_after_cursor() {
        let mut app = test_app_with_text("priold");
        app.editor.active_buffer_mut().set_cursor(3);
        let context = completion_context(&mut app);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(completion_item("println")),
            },
        )));

        assert_eq!(app.editor.active_buffer().rope.to_string(), "println");
        assert_eq!(app.editor.active_buffer().cursor(), 7);
    }

    #[test]
    fn apply_lsp_completion_text_edit_converts_utf16_after_non_bmp_character() {
        let mut app = test_app_with_text("a😀pri tail");
        let mut item = completion_item("ignored fallback");
        item.text_edit = Some(crate::core::lsp_types::LspTextEdit {
            // `a` is one UTF-16 unit and 😀 is two, so `pri` spans 3..6.
            range: lsp_range(0, 3, 0, 6),
            new_text: "print".to_string(),
        });
        let context = completion_context(&mut app);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(item),
            },
        )));

        assert_eq!(app.editor.active_buffer().rope.to_string(), "a😀print tail");
        assert_eq!(
            app.editor.active_buffer().cursor(),
            "a😀print".chars().count()
        );
    }

    #[test]
    fn apply_lsp_completion_groups_primary_and_additional_text_edits() {
        let mut app = test_app_with_text("use old;\nfn main() { pri }\n");
        let mut item = completion_item("ignored fallback");
        item.text_edit = Some(crate::core::lsp_types::LspTextEdit {
            range: lsp_range(1, 12, 1, 15),
            new_text: "print".to_string(),
        });
        item.additional_text_edits = vec![crate::core::lsp_types::LspTextEdit {
            range: lsp_range(0, 4, 0, 7),
            new_text: "new".to_string(),
        }];
        let context = completion_context(&mut app);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(item),
            },
        )));

        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "use new;\nfn main() { print }\n"
        );
        assert!(app.editor.active_buffer_mut().undo());
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "use old;\nfn main() { pri }\n"
        );
    }

    #[test]
    fn basic_lsp_snippet_expansion_uses_defaults_and_final_tabstop() {
        let expanded = expand_lsp_snippet("fn ${1:name}(${2:arg}) {\n\t$0\n}");

        assert_eq!(expanded.text, "fn name(arg) {\n\t\n}");
        assert_eq!(
            expanded.cursor_char_offset,
            "fn name(arg) {\n\t".chars().count()
        );
        assert_eq!(
            expanded
                .tabstops
                .iter()
                .map(|tabstop| tabstop.index)
                .collect::<Vec<_>>(),
            [1, 2, 0]
        );
        assert_eq!(expanded.tabstops[0].ranges, [(3, 7)]);
        assert_eq!(expanded.tabstops[1].ranges, [(8, 11)]);
    }

    #[test]
    fn lsp_snippet_expansion_orders_tabstops_mirrors_defaults_and_degrades_safely() {
        let expanded =
            expand_lsp_snippet("${2:two} ${1|one,two|} $2 ${TM_FILENAME} ${1/one/ONE/} $0");

        assert_eq!(expanded.text, "two one two ${TM_FILENAME} ${1/one/ONE/} ");
        assert_eq!(
            expanded
                .tabstops
                .iter()
                .map(|tabstop| tabstop.index)
                .collect::<Vec<_>>(),
            [1, 2, 0]
        );
        assert_eq!(expanded.tabstops[0].ranges, [(4, 7)]);
        assert_eq!(expanded.tabstops[1].ranges, [(0, 3), (8, 11)]);
    }

    #[test]
    fn lsp_snippet_session_selects_navigates_and_updates_mirrors() {
        let mut app = test_app_with_text("");
        app.editor.mode = mode::Mode::Insert;
        let context = completion_context(&mut app);
        let mut item = completion_item("ignored");
        item.insert_text = Some("${1:name} = $1; ${2:value}; $0".to_string());
        item.insert_text_format = Some(2);

        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(item),
            },
        )));

        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "name = name; value; "
        );
        assert_eq!(
            app.editor.active_buffer().selection_text().as_deref(),
            Some("name")
        );
        assert_eq!(
            app.lsp_snippet_session
                .as_ref()
                .map(|session| session.tabstops[session.active].index),
            Some(1)
        );

        app.dispatch(Action::Core(CoreAction::InsertText("key".to_string())));
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "key = key; value; "
        );
        assert_eq!(app.editor.active_buffer().cursor(), 3);
        app.dispatch(Action::Core(CoreAction::InsertChar('s')));
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "keys = keys; value; "
        );
        app.dispatch(Action::Core(CoreAction::DeleteBackward));
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "key = key; value; "
        );

        app.dispatch(Action::Core(CoreAction::InsertChar('\t')));
        assert_eq!(
            app.editor.active_buffer().selection_text().as_deref(),
            Some("value")
        );
        app.dispatch(Action::Core(CoreAction::Dedent));
        assert_eq!(
            app.editor.active_buffer().selection_text().as_deref(),
            Some("key")
        );
        app.dispatch(Action::Core(CoreAction::InsertChar('\t')));
        app.dispatch(Action::Core(CoreAction::InsertChar('x')));
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "key = key; x; "
        );

        app.dispatch(Action::Core(CoreAction::InsertChar('\t')));
        assert!(app.lsp_snippet_session.is_none());
        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(
            app.editor.active_buffer().cursor(),
            app.editor.active_buffer().rope.len_chars()
        );
    }

    #[test]
    fn snippet_tab_navigation_wins_when_an_automatic_completion_popup_is_visible() {
        let mut app = test_app_with_text("");
        app.editor.mode = mode::Mode::Insert;
        let context = completion_context(&mut app);
        let mut snippet = completion_item("ignored");
        snippet.insert_text = Some("${1:name} ${2:value} $0".to_string());
        snippet.insert_text_format = Some(2);
        app.dispatch(Action::App(AppAction::Integration(
            IntegrationAction::ApplyLspCompletion {
                context,
                item: Box::new(snippet),
            },
        )));

        let context = completion_context(&mut app);
        app.apply_plugin_outputs(vec![PluginOutput::ShowLspCompletions {
            context,
            items: vec![completion_item("nextCandidate")],
        }]);
        assert!(app.compositor.is_lsp_completion_active());

        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        let event_result = app.compositor.handle_key_with_snippet_tabstops(
            tab,
            &app.registry,
            &app.editor.language_registry,
            &app.config,
            &app.key_state,
            app.lsp_snippet_session_is_current(),
        );
        assert!(matches!(event_result, EventResult::Ignored));
        let action =
            crate::input::keymap::resolve(tab, &mut app.key_state, &app.editor.mode, false);
        app.dispatch(action);

        assert_eq!(
            app.lsp_snippet_session
                .as_ref()
                .map(|session| session.tabstops[session.active].index),
            Some(2)
        );
        assert_eq!(
            app.editor.active_buffer().selection_text().as_deref(),
            Some("value")
        );
        assert!(!app.compositor.is_lsp_completion_active());
    }

    #[test]
    fn lsp_snippet_session_cancels_on_movement_mode_and_buffer_changes() {
        let make_session = |app: &mut App| {
            app.editor.mode = mode::Mode::Insert;
            let context = completion_context(app);
            let mut item = completion_item("ignored");
            item.insert_text = Some("${1:name} $0".to_string());
            item.insert_text_format = Some(2);
            app.dispatch(Action::App(AppAction::Integration(
                IntegrationAction::ApplyLspCompletion {
                    context,
                    item: Box::new(item),
                },
            )));
            assert!(app.lsp_snippet_session.is_some());
        };

        let mut app = test_app_with_text("");
        make_session(&mut app);
        app.dispatch(Action::Core(CoreAction::MoveRight));
        assert!(app.lsp_snippet_session.is_none());

        let mut app = test_app_with_text("");
        make_session(&mut app);
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Normal)));
        assert!(app.lsp_snippet_session.is_none());

        let mut app = test_app_with_text("");
        make_session(&mut app);
        app.dispatch(Action::Core(CoreAction::NewBuffer));
        assert!(app.lsp_snippet_session.is_none());
    }

    #[test]
    fn dirty_close_request_sets_confirmation_and_message() {
        let mut app = test_app_with_text("");
        app.editor.active_buffer_mut().dirty = true;

        assert!(!app.dispatch(Action::App(AppAction::Buffer(BufferAction::CloseBuffer))));
        assert!(app.close_confirm);
        assert_eq!(app.editor.message.as_deref(), Some(DIRTY_CLOSE_WARNING));
        assert_eq!(app.editor.buffer_count(), 1);
    }

    #[test]
    fn close_confirmation_ctrl_c_force_closes_buffer() {
        let mut app = test_app_with_text("");
        app.editor.new_buffer();
        app.editor.active_buffer_mut().dirty = true;
        app.close_confirm = true;
        let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        app.resolve_close_confirmation(key);

        assert!(!app.close_confirm);
        assert_eq!(app.editor.buffer_count(), 1);
        assert_eq!(app.editor.message, None);
    }

    #[test]
    fn close_confirmation_other_key_aborts() {
        let mut app = test_app_with_text("");
        app.editor.new_buffer();
        app.editor.active_buffer_mut().dirty = true;
        app.close_confirm = true;
        let key = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);

        app.resolve_close_confirmation(key);

        assert!(!app.close_confirm);
        assert_eq!(app.editor.buffer_count(), 2);
        assert_eq!(app.editor.message.as_deref(), Some(CLOSE_ABORTED_MESSAGE));
    }

    #[test]
    fn window_split_creates_scratch_and_focuses_new_window() {
        let mut app = test_app_with_text("alpha\n");
        assert_eq!(app.compositor.window_count(), 1);

        app.dispatch(Action::App(AppAction::Window(WindowAction::WindowSplit(
            crate::input::action::WindowSplitAxis::Vertical,
        ))));

        assert_eq!(app.compositor.window_count(), 2);
        assert_eq!(app.editor.buffer_count(), 2);
        assert_eq!(app.editor.active_buffer().id, 2);
        assert!(app.editor.active_buffer().file_path.is_none());
    }

    #[test]
    fn window_close_current_with_multiple_windows_closes_only_window() {
        let mut app = test_app_with_text("alpha\n");
        app.dispatch(Action::App(AppAction::Window(WindowAction::WindowSplit(
            crate::input::action::WindowSplitAxis::Vertical,
        ))));
        assert_eq!(app.compositor.window_count(), 2);
        assert_eq!(app.editor.buffer_count(), 2);

        app.dispatch(Action::App(AppAction::Window(
            WindowAction::WindowCloseCurrent,
        )));

        assert_eq!(app.compositor.window_count(), 1);
        assert_eq!(app.editor.buffer_count(), 2);
    }

    #[test]
    fn window_close_current_single_window_routes_to_close_buffer() {
        let mut editor = Editor::new();
        editor.new_buffer();
        let mut app = App::new(editor, Config::default(), Some(Path::new(".")));
        assert_eq!(app.compositor.window_count(), 1);
        assert_eq!(app.editor.buffer_count(), 2);

        assert!(!app.dispatch(Action::App(AppAction::Window(
            WindowAction::WindowCloseCurrent
        ))));

        assert_eq!(app.compositor.window_count(), 1);
        assert_eq!(app.editor.buffer_count(), 1);
    }

    #[test]
    fn force_close_reconciles_window_buffer_refs() {
        let mut app = test_app_with_text("alpha\n");
        app.dispatch(Action::App(AppAction::Window(WindowAction::WindowSplit(
            crate::input::action::WindowSplitAxis::Vertical,
        ))));
        assert_eq!(app.compositor.window_count(), 2);

        app.editor.active_buffer_mut().dirty = true;
        app.dispatch(Action::App(AppAction::Buffer(BufferAction::CloseBuffer)));
        assert!(app.close_confirm);

        app.resolve_close_confirmation(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.close_confirm);
        assert_eq!(app.editor.buffer_count(), 1);
        assert_eq!(app.compositor.window_count(), 2);

        let (cols, rows) = app.layout_dims();
        let next = app
            .compositor
            .focus_next_window(cols, rows)
            .expect("focus next");
        assert_eq!(next, app.editor.active_buffer().id);
    }

    #[test]
    fn search_cancel_restores_horizontal_scroll() {
        let mut app = test_app_with_text("0123456789abcdefghijklmnopqrstuvwxyz\n");
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 8;
            buf.scroll_offset = 2;
            buf.horizontal_scroll_offset = 4;
        }

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::SearchCancel {
                saved_cursor: 1,
                saved_scroll: 0,
                saved_horizontal_scroll: 2,
            },
        )));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.cursors[0], 1);
        assert_eq!(buf.scroll_offset, 0);
        assert_eq!(buf.horizontal_scroll_offset, 2);
    }

    #[test]
    fn search_cancel_clamps_saved_cursor_to_buffer_len() {
        let mut app = test_app_with_text("short\n");

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::SearchCancel {
                saved_cursor: 3303,
                saved_scroll: 0,
                saved_horizontal_scroll: 0,
            },
        )));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.cursors[0], buf.rope.len_chars());
    }

    #[test]
    fn visual_v_first_press_does_not_extend_selection() {
        // v in normal mode enters Visual; the selection is empty at that point.
        // A subsequent v expands; before any subsequent v, the selection has no extent.
        let mut app = test_app_with_text("hello world\n");
        app.editor.active_buffer_mut().cursors[0] = 2;
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Visual)));
        assert_eq!(app.editor.mode, mode::Mode::Visual);
        let range = app.editor.active_buffer().selection_range();
        assert!(matches!(range, Some((s, e)) if s == e));
    }

    #[test]
    fn visual_v_chain_expands_word_then_line() {
        let mut app = test_app_with_text("hello world\nbye\n");
        app.editor.active_buffer_mut().cursors[0] = 2; // inside "hello"
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Visual)));

        // 1st v in visual: word
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        assert_eq!(app.editor.active_buffer().selection_range(), Some((0, 5)));

        // 2nd v: no enclosing brackets, so → line
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        assert_eq!(app.editor.active_buffer().selection_range(), Some((0, 12)));

        // 3rd v: only "whole file" remains
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        let len = app.editor.active_buffer().rope.len_chars();
        assert_eq!(app.editor.active_buffer().selection_range(), Some((0, len)));
    }

    #[test]
    fn visual_v_chain_grabs_brackets_when_present() {
        let mut app = test_app_with_text("foo(bar baz qux)\n");
        app.editor.active_buffer_mut().cursors[0] = 4; // inside "bar"
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Visual)));
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        // word "bar"
        assert_eq!(app.editor.active_buffer().selection_range(), Some((4, 7)));
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        // bracket pair "(bar baz qux)"
        assert_eq!(app.editor.active_buffer().selection_range(), Some((3, 16)));
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        // line
        assert_eq!(app.editor.active_buffer().selection_range(), Some((0, 17)));
    }

    #[test]
    fn visual_v_resets_chain_after_cursor_movement() {
        let mut app = test_app_with_text("alpha beta gamma\n");
        app.editor.active_buffer_mut().cursors[0] = 1; // inside "alpha"
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Visual)));
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        assert_eq!(app.editor.active_buffer().selection_range(), Some((0, 5))); // "alpha"

        // User moves cursor (e.g. with l): selection extends, but chain anchor changes.
        app.editor.active_buffer_mut().cursors[0] = 12; // inside "gamma"
        app.editor.active_buffer_mut().selections[0] = None;

        // Next v should restart at the new cursor and select word "gamma".
        app.dispatch(Action::Core(CoreAction::VisualExpand));
        assert_eq!(app.editor.active_buffer().selection_range(), Some((11, 16)));
    }

    #[test]
    fn normal_word_move_sets_anchor() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForward));

        assert_eq!(app.editor.active_buffer().selection_anchor(), Some(0));
    }

    #[test]
    fn normal_word_move_no_select_keeps_anchor_cleared() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForwardNoSelect));
        assert!(!app.editor.active_buffer().has_selection());

        app.dispatch(Action::Core(CoreAction::MoveWordBackwardNoSelect));
        assert!(!app.editor.active_buffer().has_selection());
    }

    #[test]
    fn normal_cursor_move_clears_anchor() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        assert!(app.editor.active_buffer().has_selection());

        app.dispatch(Action::Core(CoreAction::MoveRight));
        assert!(!app.editor.active_buffer().has_selection());
    }

    #[test]
    fn visual_to_insert_clears_anchor() {
        let mut app = test_app_with_text("abcd");
        app.editor.mode = mode::Mode::Visual;
        app.editor.active_buffer_mut().set_anchor();
        app.dispatch(Action::Core(CoreAction::MoveRight));
        assert!(app.editor.active_buffer().has_selection());

        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));
        assert_eq!(app.editor.mode, mode::Mode::Insert);
        assert!(!app.editor.active_buffer().has_selection());
    }

    #[test]
    fn insert_char_lf_uses_plain_newline_without_autoindent() {
        let mut app = test_app_with_text("    alpha");
        let end = app.editor.active_buffer().rope.len_chars();
        app.editor.active_buffer_mut().cursors[0] = end;
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Char('\n'), KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        assert_eq!(
            action,
            Action::Core(CoreAction::InsertText("\n".to_string()))
        );
        app.dispatch(action);
        assert_eq!(app.editor.active_buffer().rope.to_string(), "    alpha\n");
    }

    #[test]
    fn insert_enter_keeps_autoindent_behavior() {
        let mut app = test_app_with_text("    alpha");
        let end = app.editor.active_buffer().rope.len_chars();
        app.editor.active_buffer_mut().cursors[0] = end;
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        assert_eq!(action, Action::Core(CoreAction::InsertNewline));
        app.dispatch(action);
        assert_eq!(
            app.editor.active_buffer().rope.to_string(),
            "    alpha\n    "
        );
    }

    #[test]
    fn numeric_g_jumps_to_line_number() {
        let mut app = test_app_with_text("line1\nline2\nline3\n");
        assert!(app.collect_count_prefix(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE,)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        app.dispatch_resolved_key_action(action);
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn count_prefix_repeats_line_selection_until_eof() {
        let mut app = test_app_with_text("one\ntwo\nthree\nfour\n");
        app.editor.active_buffer_mut().move_down();
        app.editor.mode = mode::Mode::Normal;

        assert!(app.collect_count_prefix(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE,)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        app.dispatch_resolved_key_action(action);

        assert_eq!(app.editor.mode, mode::Mode::Visual);
        assert_eq!(
            app.editor.active_buffer().selection_text(),
            Some("two\nthree\nfour\n".to_string())
        );
        assert_eq!(app.pending_count, None);
    }

    #[test]
    fn count_prefix_repeats_direct_motions() {
        let mut app = test_app_with_text("a\nb\nc\nd\n");
        app.editor.mode = mode::Mode::Normal;

        assert!(app.collect_count_prefix(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE,)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        app.dispatch_resolved_key_action(action);

        assert_eq!(app.editor.active_buffer().cursor_line(), 3);
        assert_eq!(app.pending_count, None);
    }

    #[test]
    fn bare_zero_keeps_line_start_behavior() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;
        app.editor.active_buffer_mut().move_right();
        app.editor.active_buffer_mut().move_right();
        assert_eq!(app.editor.active_buffer().cursors[0], 2);

        assert!(!app.collect_count_prefix(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE,)));

        let action = crate::input::keymap::resolve(
            KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE),
            &mut app.key_state,
            &app.editor.mode,
            app.editor.macro_recorder.is_recording(),
        );

        app.dispatch_resolved_key_action(action);

        assert_eq!(app.editor.active_buffer().cursors[0], 0);
        assert_eq!(app.pending_count, None);
    }

    #[test]
    fn small_moves_do_not_create_jumps() {
        let mut app = test_app_with_text("a\nb\n");
        app.dispatch(Action::Core(CoreAction::MoveDown));
        app.dispatch(Action::Core(CoreAction::MoveUp));
        assert!(app.editor.jump_list_entries().is_empty());

        app.dispatch(Action::Core(CoreAction::MoveToFileEnd));
        assert_eq!(app.editor.jump_list_entries().len(), 2);
    }

    #[test]
    fn jump_label_includes_word_under_cursor() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let tmp_root = canonical(temp.path());
        let app = App::new(Editor::new(), Config::default(), Some(temp.path()));
        let location = JumpLocation {
            doc_id: 1,
            file_path: Some(tmp_root.join("src/main.rs")),
            cursor: 5,
            line: 0,
            char_col: 5,
        };

        let label = app.jump_label_for_location(&location, Some("let answer = 42;"));
        assert_eq!(label, "src/main.rs:1:6  answer");
    }

    #[test]
    fn jump_label_omits_word_when_cursor_not_on_word_char() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        let tmp_root = canonical(temp.path());
        let app = App::new(Editor::new(), Config::default(), Some(temp.path()));
        let location = JumpLocation {
            doc_id: 1,
            file_path: Some(tmp_root.join("src/main.rs")),
            cursor: 3,
            line: 0,
            char_col: 3,
        };

        let label = app.jump_label_for_location(&location, Some("let answer = 42;"));
        assert_eq!(label, "src/main.rs:1:4");
        assert!(!label.ends_with("  "));
    }

    #[test]
    fn insert_transaction_marks_each_edited_line_once() {
        let mut app = test_app_with_text("abc\ndef\n");
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));
        app.dispatch(Action::Core(CoreAction::InsertChar('X')));
        app.dispatch(Action::Core(CoreAction::InsertChar('Y')));
        app.dispatch(Action::Core(CoreAction::MoveDown));
        app.dispatch(Action::Core(CoreAction::InsertChar('Z')));
        assert!(app.editor.jump_list_entries().is_empty());

        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Normal)));
        let lines: Vec<usize> = app
            .editor
            .jump_list_entries()
            .iter()
            .map(|loc| loc.line)
            .collect();
        assert_eq!(lines, vec![0, 1]);
    }

    #[test]
    fn normal_word_then_delete_deletes_selection_not_single_char() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        let (start, end) = app
            .editor
            .active_buffer()
            .selection_range()
            .expect("word motion should set selection");
        let selected_len = end - start;
        assert!(selected_len > 1);
        let before_len = app.editor.active_buffer().rope.len_chars();

        app.dispatch(Action::Core(CoreAction::DeleteSelection));

        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(
            app.editor.active_buffer().rope.len_chars(),
            before_len - selected_len
        );
    }

    #[test]
    fn insert_typing_over_shift_selection_replaces_it() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Insert;
        app.editor.active_buffer_mut().cursors[0] = 0;

        // Shift+Right twice to select "he".
        app.dispatch(Action::Core(CoreAction::ExtendRight));
        app.dispatch(Action::Core(CoreAction::ExtendRight));
        assert!(app.editor.active_buffer().has_selection());

        // Typing a char replaces the selection rather than appending.
        app.dispatch(Action::Core(CoreAction::InsertChar('X')));

        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.active_buffer().rope.to_string(), "Xllo world");
    }

    #[test]
    fn insert_text_over_shift_selection_replaces_it() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Insert;
        app.editor.active_buffer_mut().cursors[0] = 0;

        app.dispatch(Action::Core(CoreAction::ExtendRight));
        app.dispatch(Action::Core(CoreAction::ExtendRight));
        assert!(app.editor.active_buffer().has_selection());

        // IME / pasted text (e.g. Japanese) also replaces the selection.
        app.dispatch(Action::Core(CoreAction::InsertText("日本".to_string())));

        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.active_buffer().rope.to_string(), "日本llo world");
    }

    #[test]
    fn normal_e_from_word_start_selects_full_word_and_lands_on_word_end() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForwardEnd));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.char(buf.display_cursor()), 'o');
        assert_eq!(buf.selection_text(), Some("hello".to_string()));
    }

    #[test]
    fn normal_yank_prefers_selection_over_line() {
        let mut app = test_app_with_text("hello world\nnext\n");
        app.editor.mode = mode::Mode::Normal;

        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        assert!(app.editor.active_buffer().has_selection());

        app.dispatch(Action::Core(CoreAction::Yank));

        assert_eq!(app.editor.register.as_deref(), Some("hello "));
        assert!(app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.message.as_deref(), Some("Yanked 6 chars"));
    }

    #[test]
    fn visual_yank_keeps_selection() {
        let mut app = test_app_with_text("hello");
        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
        }
        assert!(app.editor.active_buffer().has_selection());

        app.dispatch(Action::Core(CoreAction::YankSelection));

        assert_eq!(app.editor.register.as_deref(), Some("he"));
        assert!(app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.mode, mode::Mode::Normal);
        assert_eq!(app.editor.message.as_deref(), Some("Yanked 2 chars"));
    }

    #[test]
    fn add_cursor_to_next_match_uses_visual_selection_and_exits_visual() {
        let mut app = test_app_with_text("foo bar foo baz foo");
        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 0;
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
            buf.move_right();
        }

        app.dispatch(Action::Core(CoreAction::AddCursorToNextMatch));

        assert_eq!(app.editor.mode, mode::Mode::Normal);
        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.search.pattern, "foo");
        assert_eq!(app.editor.active_buffer().cursor_count(), 2);
        assert!(app.editor.active_buffer().cursors.contains(&8));
    }

    #[test]
    fn add_cursor_to_next_match_from_visual_does_not_record_jump_entries() {
        let mut app = test_app_with_text("foo bar foo baz foo");
        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 0;
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
            buf.move_right();
        }

        app.dispatch(Action::Core(CoreAction::AddCursorToNextMatch));

        assert!(
            app.editor.jump_list_entries().is_empty(),
            "add-cursor should not add synthetic jump entries"
        );
    }

    #[test]
    fn add_cursor_to_prev_match_uses_existing_search_pattern() {
        let mut app = test_app_with_text("foo bar foo baz foo");
        app.editor.mode = mode::Mode::Normal;
        app.editor.search_update("foo");
        app.editor.active_buffer_mut().cursors[0] = 8;

        app.dispatch(Action::Core(CoreAction::AddCursorToPrevMatch));

        assert_eq!(app.editor.active_buffer().cursor_count(), 2);
        assert!(app.editor.active_buffer().cursors.contains(&0));
    }

    #[test]
    fn add_cursor_to_next_match_without_selection_or_search_shows_message() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;
        app.editor.search.clear();

        app.dispatch(Action::Core(CoreAction::AddCursorToNextMatch));

        assert_eq!(
            app.editor.message.as_deref(),
            Some("No selection or active search pattern")
        );
        assert_eq!(app.editor.active_buffer().cursor_count(), 1);
    }

    #[test]
    fn add_cursor_to_all_matches_adds_a_cursor_at_every_occurrence() {
        let mut app = test_app_with_text("foo bar foo baz foo");
        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 0;
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
            buf.move_right();
        }

        app.dispatch(Action::Core(CoreAction::AddCursorToAllMatches));

        assert_eq!(app.editor.mode, mode::Mode::Normal);
        assert!(!app.editor.active_buffer().has_selection());
        assert_eq!(app.editor.search.pattern, "foo");
        // The primary cursor sits inside the first match, so a cursor is added
        // at every other occurrence.
        assert_eq!(app.editor.active_buffer().cursor_count(), 3);
        assert!(app.editor.active_buffer().cursors.contains(&8));
        assert!(app.editor.active_buffer().cursors.contains(&16));
    }

    #[test]
    fn add_cursor_to_all_matches_without_selection_or_search_shows_message() {
        let mut app = test_app_with_text("hello world");
        app.editor.mode = mode::Mode::Normal;
        app.editor.search.clear();

        app.dispatch(Action::Core(CoreAction::AddCursorToAllMatches));

        assert_eq!(
            app.editor.message.as_deref(),
            Some("No selection or active search pattern")
        );
        assert_eq!(app.editor.active_buffer().cursor_count(), 1);
    }

    #[test]
    fn add_cursor_to_all_matches_reuses_existing_search_pattern() {
        let mut app = test_app_with_text("foo bar foo baz foo");
        app.editor.mode = mode::Mode::Normal;
        app.editor.search_update("foo");
        app.editor.active_buffer_mut().cursors[0] = 0;

        app.dispatch(Action::Core(CoreAction::AddCursorToAllMatches));

        assert_eq!(app.editor.active_buffer().cursor_count(), 3);
        let mut sorted = app.editor.active_buffer().cursors.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 8, 16]);
    }

    #[test]
    fn normal_word_motion_matches_flowchart_tb_example() {
        let mut app = test_app_with_text("flowchart TB\n    Start[hourly_flow start]\n");
        app.editor.mode = mode::Mode::Normal;

        // 1) w on 'f' lands display cursor on space between 't' and 'T'
        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.char(buf.display_cursor()), ' ');

        // 2) w on that space selects "TB" and display cursor lands on 'B'
        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.char(buf.display_cursor()), 'B');
        assert_eq!(buf.selection_text(), Some("TB".to_string()));

        // 3) w on displayed 'B' crosses to next line and stops at indent before 'S'
        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.char(buf.display_cursor()), ' ');
        assert_eq!(buf.selection_text(), Some("\n    ".to_string()));

        // 4) w on 'S' moves to 't' while selecting "Start"
        app.dispatch(Action::Core(CoreAction::MoveWordForward));
        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.char(buf.display_cursor()), 't');
        assert_eq!(buf.selection_text(), Some("Start".to_string()));
    }

    #[test]
    fn wrap_selection_in_normal_mode_with_brackets() {
        let mut app = test_app_with_text("hello");
        app.editor.mode = mode::Mode::Normal;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 1;
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
            buf.move_right();
        }

        app.dispatch(Action::Core(CoreAction::WrapSelection {
            open: '[',
            close: ']',
        }));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.to_string(), "h[ell]o");
        assert_eq!(buf.cursors[0], 2);
        assert!(!buf.has_selection());
        assert_eq!(app.editor.mode, mode::Mode::Normal);
    }

    #[test]
    fn wrap_selection_in_visual_mode_with_parentheses_exits_visual() {
        let mut app = test_app_with_text("hello");
        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 1;
            buf.set_anchor();
            buf.move_right();
            buf.move_right();
            buf.move_right();
        }

        app.dispatch(Action::Core(CoreAction::WrapSelection {
            open: '(',
            close: ')',
        }));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.to_string(), "h(ell)o");
        assert_eq!(buf.cursors[0], 2);
        assert!(!buf.has_selection());
        assert_eq!(app.editor.mode, mode::Mode::Normal);
    }

    #[test]
    fn wrap_selection_noops_without_or_with_empty_selection() {
        let mut app = test_app_with_text("hello");
        app.editor.mode = mode::Mode::Normal;
        let before = app.editor.active_buffer().rope.to_string();
        let before_cursor = app.editor.active_buffer().cursors[0];

        app.dispatch(Action::Core(CoreAction::WrapSelection {
            open: '[',
            close: ']',
        }));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.to_string(), before);
        assert_eq!(buf.cursors[0], before_cursor);
        assert!(!buf.has_selection());

        app.editor.mode = mode::Mode::Visual;
        {
            let buf = app.editor.active_buffer_mut();
            buf.cursors[0] = 2;
            buf.set_anchor();
        }
        let before = app.editor.active_buffer().rope.to_string();

        app.dispatch(Action::Core(CoreAction::WrapSelection {
            open: '(',
            close: ')',
        }));

        let buf = app.editor.active_buffer();
        assert_eq!(buf.rope.to_string(), before);
        assert_eq!(app.editor.mode, mode::Mode::Visual);
        assert!(buf.has_selection());
    }

    #[test]
    fn create_default_config_writes_missing_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("gargo").join("config.toml");
        let mut app = test_app_with_text("");

        let msg = app.create_default_config_at_path(&path).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&written).unwrap();

        assert!(msg.contains("Config written:"));
        assert_eq!(cfg.tab_width, 4);
        assert_eq!(cfg.horizontal_scroll_margin, 5);
        assert!(cfg.show_line_number);
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.theme.preset, "ansi_dark");
        assert!(cfg.theme.captures.is_empty());
        assert_eq!(app.config.tab_width, 4);
        assert_eq!(app.config.horizontal_scroll_margin, 5);
        assert_eq!(app.config.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(app.config.git.gutter_debounce_normal_ms, 96);
        assert_eq!(app.config.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(app.config.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(app.config.theme.preset, "ansi_dark");
    }

    #[test]
    fn create_default_config_preserves_existing_values_and_fills_missing() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("gargo").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
tab_width = 2
[plugins]
enabled = ["diff_ui"]
"#,
        )
        .unwrap();

        let mut app = test_app_with_text("");
        let _ = app.create_default_config_at_path(&path).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&written).unwrap();

        assert_eq!(cfg.tab_width, 2);
        assert_eq!(cfg.horizontal_scroll_margin, 5);
        assert_eq!(cfg.plugins.enabled, vec!["diff_ui"]);
        assert!(cfg.show_line_number);
        assert_eq!(cfg.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(cfg.git.gutter_debounce_normal_ms, 96);
        assert_eq!(cfg.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(cfg.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(cfg.theme.preset, "ansi_dark");
        assert_eq!(app.config.tab_width, 2);
        assert_eq!(app.config.horizontal_scroll_margin, 5);
        assert_eq!(app.config.git.gutter_debounce_high_priority_ms, 1);
        assert_eq!(app.config.git.gutter_debounce_normal_ms, 96);
        assert_eq!(app.config.git.git_view_diff_cache_max_entries, 64);
        assert_eq!(app.config.git.git_view_diff_prefetch_radius, 1);
        assert_eq!(app.config.theme.preset, "ansi_dark");
    }

    #[test]
    fn create_default_config_keeps_invalid_existing_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("gargo").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let invalid = "debug = [";
        fs::write(&path, invalid).unwrap();
        let mut app = test_app_with_text("");

        let err = app.create_default_config_at_path(&path).unwrap_err();
        let after = fs::read_to_string(&path).unwrap();

        assert!(err.contains("Config parse failed:"));
        assert_eq!(after, invalid);
    }

    #[test]
    fn os_appearance_switches_between_the_configured_presets() {
        let mut app = test_app_with_text("");
        app.config.theme.follow_os_appearance = true;
        app.config.theme.preset_dark = "gargo_contrast".to_string();
        app.config.theme.preset_light = "gargo_sepia".to_string();

        app.apply_os_appearance(Appearance::Dark);
        assert_eq!(app.config.theme.preset, "gargo_contrast");
        assert_eq!(app.theme.ui.status_bg, Theme::gargo_contrast().ui.status_bg);

        app.apply_os_appearance(Appearance::Light);
        assert_eq!(app.config.theme.preset, "gargo_sepia");
        assert_eq!(app.theme.ui.status_bg, Theme::gargo_sepia().ui.status_bg);
    }

    #[test]
    fn os_appearance_is_ignored_when_following_is_off() {
        let mut app = test_app_with_text("");
        assert!(!app.config.theme.follow_os_appearance);

        app.apply_os_appearance(Appearance::Light);

        assert_eq!(app.config.theme.preset, "ansi_dark");
    }

    /// The picker is what the user is looking at; an OS change mid-preview
    /// must not yank the theme out from under them.
    #[test]
    fn os_appearance_does_not_fight_a_live_preview() {
        let mut app = test_app_with_text("");
        app.config.theme.follow_os_appearance = true;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_sepia".to_string()),
        )));
        app.apply_os_appearance(Appearance::Dark);

        assert_eq!(app.theme.ui.status_bg, Theme::gargo_sepia().ui.status_bg);
    }

    #[test]
    fn choosing_a_theme_by_hand_pauses_following() {
        let mut app = test_app_with_text("");
        app.config.theme.follow_os_appearance = true;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::SetTheme("gargo_dim".to_string()),
        )));

        assert!(!app.config.theme.follow_os_appearance);
        app.apply_os_appearance(Appearance::Light);
        assert_eq!(app.config.theme.preset, "gargo_dim");
    }

    #[test]
    fn follow_off_keeps_no_poller_running() {
        let mut app = test_app_with_text("");
        app.config.theme.follow_os_appearance = false;
        app.sync_appearance_runtime();
        assert!(app.appearance_runtime.is_none());

        app.config.theme.follow_os_appearance = true;
        app.sync_appearance_runtime();
        assert!(app.appearance_runtime.is_some());

        app.config.theme.follow_os_appearance = false;
        app.sync_appearance_runtime();
        assert!(app.appearance_runtime.is_none());
    }

    #[test]
    fn theme_preview_applies_without_touching_config() {
        let mut app = test_app_with_text("");
        let before = app.theme.ui.status_bg;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_sepia".to_string()),
        )));

        assert_ne!(app.theme.ui.status_bg, before);
        assert!(app.theme_preview_active);
        assert_eq!(
            app.config.theme.preset, "ansi_dark",
            "preview must not write the preset"
        );
    }

    #[test]
    fn closing_the_palette_restores_the_configured_theme() {
        let mut app = test_app_with_text("");
        let configured = app.theme.ui.status_bg;

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_contrast".to_string()),
        )));
        app.dispatch(Action::Ui(UiAction::ClosePalette));

        assert_eq!(app.theme.ui.status_bg, configured);
        assert!(!app.theme_preview_active);
    }

    /// The restore path rebuilds from config rather than replaying a value
    /// captured when the preview started — so a config change made during the
    /// preview is not silently undone.
    #[test]
    fn restore_follows_config_not_the_pre_preview_value() {
        let mut app = test_app_with_text("");

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_contrast".to_string()),
        )));
        app.config.theme.preset = "gargo_sepia".to_string();
        app.dispatch(Action::Ui(UiAction::ClosePalette));

        assert_eq!(app.theme.ui.status_bg, Theme::gargo_sepia().ui.status_bg);
    }

    #[test]
    fn setting_a_theme_writes_the_preset_and_ends_the_preview() {
        let mut app = test_app_with_text("");

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_dim".to_string()),
        )));
        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::SetTheme("gargo_dim".to_string()),
        )));

        assert_eq!(app.config.theme.preset, "gargo_dim");
        assert!(!app.theme_preview_active);
        assert_eq!(app.theme.ui.status_bg, Theme::gargo_dim().ui.status_bg);
    }

    /// User overrides sit on top of whichever preset is being previewed.
    #[test]
    fn preview_keeps_user_overrides() {
        let mut app = test_app_with_text("");
        app.config.theme.ui.accent = Some("#ff0000".to_string());

        app.dispatch(Action::App(AppAction::Workspace(
            WorkspaceAction::PreviewTheme("gargo_sepia".to_string()),
        )));

        assert_eq!(
            app.theme.ui.accent,
            Color::Rgb {
                r: 0xff,
                g: 0,
                b: 0
            }
        );
    }

    #[test]
    fn apply_config_runtime_updates_theme() {
        let mut app = test_app_with_text("");
        assert_eq!(
            app.theme.style_for_capture("keyword").unwrap().fg,
            Some(Color::Magenta)
        );

        let mut cfg = Config::default();
        cfg.theme.captures.insert(
            "keyword".to_string(),
            crate::config::ThemeCaptureConfig {
                fg: Some("dark_blue".to_string()),
                bold: Some(false),
                italic: None,
            },
        );

        let _ = app.apply_config_runtime(cfg);
        assert_eq!(
            app.theme.style_for_capture("keyword").unwrap().fg,
            Some(Color::DarkBlue)
        );
    }

    #[test]
    fn toggle_debug_updates_runtime_config_and_message() {
        let mut app = test_app_with_text("");
        assert!(!app.config.debug);

        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleDebug
        ))));
        assert!(app.config.debug);
        assert_eq!(app.editor.message.as_deref(), Some("Debug: ON"));

        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleDebug
        ))));
        assert!(!app.config.debug);
        assert_eq!(app.editor.message.as_deref(), Some("Debug: OFF"));
    }

    #[test]
    fn toggle_line_number_updates_runtime_config_and_message() {
        let mut app = test_app_with_text("");
        assert!(app.config.show_line_number);

        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleLineNumber
        ))));
        assert!(!app.config.show_line_number);
        assert_eq!(app.editor.message.as_deref(), Some("Line numbers: OFF"));

        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleLineNumber
        ))));
        assert!(app.config.show_line_number);
        assert_eq!(app.editor.message.as_deref(), Some("Line numbers: ON"));
    }

    #[test]
    fn display_motions_follow_wrapped_rows_only_while_wrap_is_on() {
        let mut app = test_app_with_text("abcdefghijkl\nnext\n");
        app.config.wrap = true;
        app.last_text_width = 4;
        app.editor.active_buffer_mut().set_cursor_line_char(0, 1);

        app.dispatch(Action::Core(CoreAction::MoveDownDisplay));
        assert_eq!(app.editor.active_buffer().cursors[0], 5);
        app.dispatch(Action::Core(CoreAction::MoveUpDisplay));
        assert_eq!(app.editor.active_buffer().cursors[0], 1);

        // With wrap off the same action is a plain line motion.
        app.config.wrap = false;
        app.dispatch(Action::Core(CoreAction::MoveDownDisplay));
        assert_eq!(app.editor.active_buffer().cursor_line(), 1);
    }

    #[test]
    fn toggle_wrap_updates_runtime_config_and_message() {
        let mut app = test_app_with_text("");
        assert!(app.config.wrap); // on by default

        app.editor.active_buffer_mut().wrap_scroll_row = 3;
        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleWrap
        ))));
        assert!(!app.config.wrap);
        assert_eq!(app.editor.message.as_deref(), Some("Line wrap: OFF"));
        // Turning wrap off drops the wrapped sub-row offset.
        assert_eq!(app.editor.active_buffer().wrap_scroll_row, 0);

        assert!(!app.dispatch_action(Action::App(AppAction::Lifecycle(
            LifecycleAction::ToggleWrap
        ))));
        assert!(app.config.wrap);
        assert_eq!(app.editor.message.as_deref(), Some("Line wrap: ON"));
    }

    // -------------------------------------------------------
    // Dot-repeat integration tests
    // -------------------------------------------------------

    #[test]
    fn dot_repeat_insert_session() {
        let mut app = test_app_with_text("");
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));
        app.dispatch(Action::Core(CoreAction::InsertChar('h')));
        app.dispatch(Action::Core(CoreAction::InsertChar('i')));
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Normal)));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "hi");

        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "hihi");
    }

    #[test]
    fn dot_repeat_single_shot_delete() {
        let mut app = test_app_with_text("abcdef");
        app.editor.mode = mode::Mode::Normal;
        app.editor.active_buffer_mut().cursors[0] = 0;
        app.editor.active_buffer_mut().set_anchor();
        app.editor.active_buffer_mut().move_right();
        app.dispatch(Action::Core(CoreAction::DeleteSelection));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "bcdef");

        app.editor.active_buffer_mut().cursors[0] = 0;
        app.editor.active_buffer_mut().set_anchor();
        app.editor.active_buffer_mut().move_right();
        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "cdef");
    }

    #[test]
    fn dot_repeat_paste() {
        let mut app = test_app_with_text("");
        app.editor.register = Some("xy".to_string());
        app.dispatch(Action::Core(CoreAction::Paste));
        assert!(app.editor.active_buffer().rope.to_string().contains("xy"));

        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        let text = app.editor.active_buffer().rope.to_string();
        // Should contain "xy" twice
        assert_eq!(text.matches("xy").count(), 2);
    }

    #[test]
    fn dot_repeat_no_prior_edit_shows_message() {
        let mut app = test_app_with_text("");
        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert_eq!(app.editor.message.as_deref(), Some("No edit to repeat"));
    }

    #[test]
    fn dot_repeat_preserves_last_edit_across_replays() {
        let mut app = test_app_with_text("");
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Insert)));
        app.dispatch(Action::Core(CoreAction::InsertChar('a')));
        app.dispatch(Action::Core(CoreAction::InsertChar('b')));
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Normal)));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "ab");

        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "abab");

        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "ababab");
    }

    #[test]
    fn dot_repeat_insert_after_cursor() {
        let mut app = test_app_with_text("x");
        app.editor.mode = mode::Mode::Normal;
        app.editor.active_buffer_mut().cursors[0] = 0;
        app.dispatch(Action::Core(CoreAction::InsertAfterCursor));
        app.dispatch(Action::Core(CoreAction::InsertChar('y')));
        app.dispatch(Action::Core(CoreAction::ChangeMode(mode::Mode::Normal)));
        assert_eq!(app.editor.active_buffer().rope.to_string(), "xy");

        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));
        assert!(
            app.editor.active_buffer().rope.to_string().contains("yy")
                || app.editor.active_buffer().rope.len_chars() == 3
        );
    }

    #[test]
    fn dot_repeat_with_macro_recording() {
        let mut app = test_app_with_text("abcdef");
        app.editor.mode = mode::Mode::Normal;
        app.editor.active_buffer_mut().cursors[0] = 0;
        app.editor.active_buffer_mut().set_anchor();
        app.editor.active_buffer_mut().move_right();

        // Record a delete as single-shot dot edit
        app.dispatch(Action::Core(CoreAction::DeleteSelection));
        let after_first_delete = app.editor.active_buffer().rope.to_string();
        assert_eq!(after_first_delete, "bcdef");

        // Start macro recording
        app.dispatch(Action::Core(CoreAction::MacroRecord('a')));
        assert!(app.editor.macro_recorder.is_recording());

        // Use dot repeat inside macro
        app.editor.active_buffer_mut().cursors[0] = 0;
        app.editor.active_buffer_mut().set_anchor();
        app.editor.active_buffer_mut().move_right();
        app.dispatch(Action::Core(CoreAction::RepeatLastEdit));

        // Stop macro
        app.dispatch(Action::Core(CoreAction::MacroStop));

        // The macro should have recorded RepeatLastEdit (not the expanded actions)
        let macro_actions = app.editor.macro_recorder.get('a').unwrap();
        assert!(macro_actions.contains(&CoreAction::RepeatLastEdit));
    }
}
