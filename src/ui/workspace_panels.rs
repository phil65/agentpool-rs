//! Right-dock project inspection panels built on `gpui_kit::component::dock`:
//!
//! - [`FilesPanel`] (`DockPlacement::Right`): lazy-loaded project file tree colored by
//!   `git status` (propagated to parent folders), with live filter, click-to-preview in
//!   [`crate::ui::panels::FileViewerPanel`], and one-click attach to the composer.
//! - [`GitChangesPanel`] (`DockPlacement::Right`): read-only `git diff HEAD` + untracked
//!   file changes viewer with status badges, `+`/`-` counters, and collapsible inline diffs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, WeakEntity, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::*,
        dock::{BasePanel, Panel, PanelControl, PanelEvent, TabGroup},
        h_flex,
        input::{Input, InputEvent, InputState},
        label::Label,
        scroll::ScrollableElement as _,
        spinner::Spinner,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    thread::{
        DiffLineKind, DirEntryItem, GitChangesSnapshot, GitFileStatus, GitStatusSnapshot,
        load_git_changes, load_git_status, read_directory_entries,
    },
};

fn git_status_color(status: GitFileStatus, cx: &App) -> Hsla {
    match status {
        GitFileStatus::Modified => cx.theme().warning,
        GitFileStatus::Added | GitFileStatus::Untracked => cx.theme().success,
        GitFileStatus::Deleted => cx.theme().danger,
        GitFileStatus::Renamed => cx.theme().info,
    }
}

fn git_status_tag(status: GitFileStatus) -> Tag {
    let tag = match status {
        GitFileStatus::Modified => Tag::warning(),
        GitFileStatus::Added | GitFileStatus::Untracked => Tag::success(),
        GitFileStatus::Deleted => Tag::danger(),
        GitFileStatus::Renamed => Tag::info(),
    };
    tag.outline().xsmall().child(status.letter())
}

// ===========================================================================
// FilesPanel (DockPlacement::Right)
// ===========================================================================

pub(crate) struct FilesPanel {
    chat: Entity<ChatAI>,
    focus_handle: FocusHandle,
    tab_group: Option<WeakEntity<TabGroup>>,
    root_cwd: PathBuf,
    expanded_dirs: HashSet<PathBuf>,
    dir_cache: HashMap<PathBuf, Vec<DirEntryItem>>,
    loading_dirs: HashSet<PathBuf>,
    git_status: GitStatusSnapshot,
    filter_input: Entity<InputState>,
    refresh_gen: u64,
    loading: bool,
}

impl FilesPanel {
    pub(crate) fn new(
        chat: Entity<ChatAI>,
        root_cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files..."));
        cx.subscribe_in(
            &filter_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
                let _ = this;
            },
        )
        .detach();

        cx.observe(&chat, |this, chat, cx| {
            let current_cwd = chat.read(cx).active_connection().cwd.clone();
            if current_cwd != this.root_cwd {
                this.set_root_cwd(current_cwd, cx);
            }
        })
        .detach();

        let mut panel = Self {
            chat,
            focus_handle: cx.focus_handle(),
            tab_group: None,
            root_cwd,
            expanded_dirs: HashSet::new(),
            dir_cache: HashMap::new(),
            loading_dirs: HashSet::new(),
            git_status: GitStatusSnapshot::default(),
            filter_input,
            refresh_gen: 0,
            loading: false,
        };
        panel.refresh(cx);
        panel
    }

    pub(crate) fn set_root_cwd(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        self.root_cwd = cwd;
        self.expanded_dirs.clear();
        self.dir_cache.clear();
        self.loading_dirs.clear();
        self.git_status = GitStatusSnapshot::default();
        self.refresh(cx);
    }

    /// Reload root directory entries, any currently expanded subdirectories, and `git status`
    /// completely off the UI thread.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let req_gen = self.refresh_gen;
        let root = self.root_cwd.clone();
        let mut dirs_to_read: Vec<PathBuf> = vec![PathBuf::new()];
        dirs_to_read.extend(self.expanded_dirs.iter().cloned());
        self.loading = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let (loaded_dirs, status) = bg
                .spawn(async move {
                    let mut map = HashMap::with_capacity(dirs_to_read.len());
                    for rel in dirs_to_read {
                        let entries = read_directory_entries(&root, &rel);
                        map.insert(rel, entries);
                    }
                    let git_status = load_git_status(&root);
                    (map, git_status)
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.refresh_gen != req_gen {
                    return;
                }
                panel.dir_cache = loaded_dirs;
                panel.git_status = status;
                panel.loading = false;
                panel.loading_dirs.clear();
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_dir(&mut self, rel_path: PathBuf, cx: &mut Context<Self>) {
        if self.expanded_dirs.contains(&rel_path) {
            self.expanded_dirs.remove(&rel_path);
            cx.notify();
            return;
        }
        self.expanded_dirs.insert(rel_path.clone());
        if self.dir_cache.contains_key(&rel_path) || self.loading_dirs.contains(&rel_path) {
            cx.notify();
            return;
        }

        self.loading_dirs.insert(rel_path.clone());
        let root = self.root_cwd.clone();
        let req_gen = self.refresh_gen;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let dir_for_bg = rel_path.clone();
            let entries = bg
                .spawn(async move { read_directory_entries(&root, &dir_for_bg) })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.refresh_gen != req_gen {
                    return;
                }
                panel.loading_dirs.remove(&rel_path);
                panel.dir_cache.insert(rel_path, entries);
                cx.notify();
            });
        })
        .detach();
    }

    fn collect_visible_rows(&self, filter_needle: &str) -> Vec<(DirEntryItem, usize)> {
        let mut out = Vec::new();
        self.collect_dir_rows(Path::new(""), 0, filter_needle, &mut out);
        out
    }

    fn collect_dir_rows(
        &self,
        rel_dir: &Path,
        depth: usize,
        filter_needle: &str,
        out: &mut Vec<(DirEntryItem, usize)>,
    ) {
        let Some(entries) = self.dir_cache.get(rel_dir) else {
            return;
        };
        for item in entries {
            let rel_str = item.rel_path.to_string_lossy().to_ascii_lowercase();
            let matches_self = filter_needle.is_empty() || rel_str.contains(filter_needle);
            if item.is_dir {
                let is_expanded = self.expanded_dirs.contains(&item.rel_path);
                if filter_needle.is_empty() {
                    out.push((item.clone(), depth));
                    if is_expanded {
                        self.collect_dir_rows(&item.rel_path, depth + 1, filter_needle, out);
                    }
                } else {
                    let mut child_rows = Vec::new();
                    if is_expanded {
                        self.collect_dir_rows(
                            &item.rel_path,
                            depth + 1,
                            filter_needle,
                            &mut child_rows,
                        );
                    }
                    if matches_self || !child_rows.is_empty() {
                        out.push((item.clone(), depth));
                        out.extend(child_rows);
                    }
                }
            } else if matches_self {
                out.push((item.clone(), depth));
            }
        }
    }
}

impl EventEmitter<PanelEvent> for FilesPanel {}

impl Focusable for FilesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for FilesPanel {
    fn panel_name(&self) -> &'static str {
        "files-tree"
    }

    fn closable(&self, _cx: &App) -> bool {
        true
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }

    fn on_added_to(
        &mut self,
        tab_group: WeakEntity<TabGroup>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.tab_group = Some(tab_group);
    }

    fn on_removed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_group = None;
        self.chat.update(cx, |chat, cx| {
            chat.on_workspace_right_panel_removed(true, window, cx);
        });
    }
}

impl Panel for FilesPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "Files"
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for FilesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root_name = self
            .root_cwd
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.root_cwd.display().to_string());
        let branch = self.git_status.branch.clone();
        let needle = self
            .filter_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let rows = self.collect_visible_rows(&needle);
        let is_connected = self.chat.read(cx).active_connection().is_connected();

        let header = v_flex()
            .gap_1p5()
            .px_2p5()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .xsmall()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                Label::new(root_name)
                                    .id("files-panel-root-name")
                                    .text_xs()
                                    .font_semibold(),
                            )
                            .when_some(branch, |d, b| {
                                d.child(Tag::secondary().outline().xsmall().child(b))
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .when(self.loading, |d| d.child(Spinner::new().xsmall()))
                            .child(
                                Button::new("files-panel-refresh")
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .tooltip("Refresh files & git status")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("files-panel-filter")
                    .test_support()
                    .child(Input::new(&self.filter_input).xsmall()),
            );

        let mut list = v_flex().p_1p5().gap_0p5().w_full();
        if rows.is_empty() && !self.loading {
            list = list.child(
                div().p_3().child(
                    Label::new(if needle.is_empty() {
                        "Folder is empty."
                    } else {
                        "No loaded files match filter."
                    })
                    .id("files-panel-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
                ),
            );
        } else {
            for (ix, (item, depth)) in rows.into_iter().enumerate() {
                let status = self.git_status.status_for(&item.rel_path);
                let name_color = status
                    .map(|s| git_status_color(s, cx))
                    .unwrap_or_else(|| cx.theme().foreground);
                let indent = px((depth as f32) * 14.0 + 4.0);
                let is_expanded = item.is_dir && self.expanded_dirs.contains(&item.rel_path);
                let rel_for_click = item.rel_path.clone();
                let abs_for_open = item.abs_path.clone();
                let abs_for_attach = item.abs_path.clone();
                let is_dir = item.is_dir;

                let mut row = div()
                    .id(("files-tree-row", ix))
                    .test_support()
                    .w_full()
                    .pl(indent)
                    .pr_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if is_dir {
                            this.toggle_dir(rel_for_click.clone(), cx);
                        } else {
                            let path = abs_for_open.clone();
                            this.chat.update(cx, |chat, cx| {
                                chat.open_file_location(path, None, window, cx);
                            });
                        }
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .flex_grow(1.0)
                            .min_w_0()
                            .overflow_hidden()
                            .when(is_dir, |d| {
                                d.child(
                                    Icon::new(if is_expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .xsmall()
                                    .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    Icon::new(if is_expanded {
                                        IconName::FolderOpen
                                    } else {
                                        IconName::Folder
                                    })
                                    .xsmall()
                                    .text_color(name_color),
                                )
                            })
                            .when(!is_dir, |d| {
                                d.child(div().w(px(12.)).flex_shrink_0()).child(
                                    Icon::new(IconName::FileText).xsmall().text_color(
                                        if status.is_some() {
                                            name_color
                                        } else {
                                            cx.theme().muted_foreground
                                        },
                                    ),
                                )
                            })
                            .child(
                                Label::new(item.name)
                                    .id(("files-tree-name", ix))
                                    .text_xs()
                                    .text_color(name_color),
                            ),
                    );

                let right_controls = h_flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .when_some(status, |d, st| {
                        d.child(
                            Label::new(st.letter())
                                .id(("files-tree-status", ix))
                                .text_xs()
                                .font_semibold()
                                .text_color(git_status_color(st, cx)),
                        )
                    })
                    .when(!is_dir && is_connected, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("files-tree-attach-{ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Plus))
                                .tooltip("Attach file to composer")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let path = abs_for_attach.clone();
                                    this.chat.update(cx, |chat, cx| {
                                        chat.attach_files(vec![path], cx);
                                    });
                                })),
                        )
                    });
                row = row.child(right_controls);
                list = list.child(row);
            }
        }

        div()
            .id("dock-files-panel")
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(list),
            )
    }
}

// ===========================================================================
// GitChangesPanel (DockPlacement::Right)
// ===========================================================================

pub(crate) struct GitChangesPanel {
    chat: Entity<ChatAI>,
    focus_handle: FocusHandle,
    tab_group: Option<WeakEntity<TabGroup>>,
    root_cwd: PathBuf,
    snapshot: GitChangesSnapshot,
    expanded_files: HashSet<PathBuf>,
    has_initialized_expansion: bool,
    refresh_gen: u64,
    loading: bool,
}

impl GitChangesPanel {
    pub(crate) fn new(chat: Entity<ChatAI>, root_cwd: PathBuf, cx: &mut Context<Self>) -> Self {
        cx.observe(&chat, |this, chat, cx| {
            let current_cwd = chat.read(cx).active_connection().cwd.clone();
            if current_cwd != this.root_cwd {
                this.root_cwd = current_cwd;
                this.expanded_files.clear();
                this.has_initialized_expansion = false;
                this.refresh(cx);
            }
        })
        .detach();

        let mut panel = Self {
            chat,
            focus_handle: cx.focus_handle(),
            tab_group: None,
            root_cwd,
            snapshot: GitChangesSnapshot::default(),
            expanded_files: HashSet::new(),
            has_initialized_expansion: false,
            refresh_gen: 0,
            loading: false,
        };
        panel.refresh(cx);
        panel
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let req_gen = self.refresh_gen;
        let root = self.root_cwd.clone();
        self.loading = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let snapshot = bg.spawn(async move { load_git_changes(&root) }).await;
            let _ = this.update(cx, |panel, cx| {
                if panel.refresh_gen != req_gen {
                    return;
                }
                if !panel.has_initialized_expansion && !snapshot.files.is_empty() {
                    for f in snapshot.files.iter().take(3) {
                        panel.expanded_files.insert(f.rel_path.clone());
                    }
                    panel.has_initialized_expansion = true;
                } else {
                    let valid: HashSet<PathBuf> =
                        snapshot.files.iter().map(|f| f.rel_path.clone()).collect();
                    panel.expanded_files.retain(|p| valid.contains(p));
                }
                panel.snapshot = snapshot;
                panel.loading = false;
                if let Some(group) = &panel.tab_group {
                    let _ = group.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl EventEmitter<PanelEvent> for GitChangesPanel {}

impl Focusable for GitChangesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for GitChangesPanel {
    fn panel_name(&self) -> &'static str {
        "git-changes"
    }

    fn closable(&self, _cx: &App) -> bool {
        true
    }

    fn zoomable(&self, _cx: &App) -> bool {
        true
    }

    fn on_added_to(
        &mut self,
        tab_group: WeakEntity<TabGroup>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.tab_group = Some(tab_group);
    }

    fn on_removed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_group = None;
        self.chat.update(cx, |chat, cx| {
            chat.on_workspace_right_panel_removed(false, window, cx);
        });
    }
}

impl Panel for GitChangesPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.snapshot.files.len();
        if count > 0 {
            format!("Changes ({count})")
        } else {
            "Changes".to_string()
        }
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        Some(PanelControl::Toolbar)
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for GitChangesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = &self.snapshot;
        let file_count = snap.files.len();
        let all_expanded = file_count > 0 && self.expanded_files.len() >= file_count;
        let is_connected = self.chat.read(cx).active_connection().is_connected();

        let header = h_flex()
            .px_2p5()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .justify_between()
            .items_center()
            .gap_1p5()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .when_some(snap.branch.clone(), |d, b| {
                        d.child(Tag::secondary().outline().xsmall().child(b))
                    })
                    .child(
                        Label::new(format!(
                            "{file_count} {}",
                            if file_count == 1 { "file" } else { "files" }
                        ))
                        .id("changes-panel-count")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                    )
                    .when(snap.total_additions > 0, |d| {
                        d.child(
                            Label::new(format!("+{}", snap.total_additions))
                                .id("changes-panel-additions")
                                .text_xs()
                                .text_color(cx.theme().success),
                        )
                    })
                    .when(snap.total_deletions > 0, |d| {
                        d.child(
                            Label::new(format!("-{}", snap.total_deletions))
                                .id("changes-panel-deletions")
                                .text_xs()
                                .text_color(cx.theme().danger),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .when(self.loading, |d| d.child(Spinner::new().xsmall()))
                    .when(file_count > 0, |d| {
                        d.child(
                            Button::new("changes-panel-toggle-all")
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .label(if all_expanded { "Collapse" } else { "Expand" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if all_expanded {
                                        this.expanded_files.clear();
                                    } else {
                                        for f in &this.snapshot.files {
                                            this.expanded_files.insert(f.rel_path.clone());
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("changes-panel-refresh")
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip("Refresh git diff")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh(cx);
                            })),
                    ),
            );

        let mut body = v_flex().p_2().gap_2().w_full();
        if !snap.is_git_repo && !self.loading {
            body = body.child(
                div().p_3().child(
                    Label::new("Active workspace folder is not a Git repository.")
                        .id("changes-panel-not-git")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                ),
            );
        } else if snap.files.is_empty() && !self.loading {
            body = body.child(
                div().p_3().child(
                    Label::new("Working tree clean — no uncommitted changes.")
                        .id("changes-panel-clean")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                ),
            );
        } else {
            for (file_ix, file) in snap.files.iter().enumerate() {
                let is_expanded = self.expanded_files.contains(&file.rel_path);
                let rel_display = file.rel_path.display().to_string();
                let rel_for_toggle = file.rel_path.clone();
                let abs_for_open = file.abs_path.clone();
                let abs_for_attach = file.abs_path.clone();
                let can_open_file = file.status != GitFileStatus::Deleted;

                let file_header = div()
                    .id(("changes-file-hdr", file_ix))
                    .test_support()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .bg(cx.theme().secondary)
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded_files.remove(&rel_for_toggle) {
                            this.expanded_files.insert(rel_for_toggle.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .flex_grow(1.0)
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                Icon::new(if is_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(cx.theme().muted_foreground),
                            )
                            .child(git_status_tag(file.status))
                            .child(
                                Label::new(rel_display)
                                    .id(("changes-file-path", file_ix))
                                    .text_xs()
                                    .font_semibold(),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .when(file.additions > 0, |d| {
                                d.child(
                                    Label::new(format!("+{}", file.additions))
                                        .id(("changes-file-add", file_ix))
                                        .text_xs()
                                        .text_color(cx.theme().success),
                                )
                            })
                            .when(file.deletions > 0, |d| {
                                d.child(
                                    Label::new(format!("-{}", file.deletions))
                                        .id(("changes-file-del", file_ix))
                                        .text_xs()
                                        .text_color(cx.theme().danger),
                                )
                            })
                            .when(can_open_file, |d| {
                                d.child(
                                    Button::new(SharedString::from(format!(
                                        "changes-file-open-{file_ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .tooltip("Open file in viewer")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        let path = abs_for_open.clone();
                                        this.chat.update(cx, |chat, cx| {
                                            chat.open_file_location(path, None, window, cx);
                                        });
                                    })),
                                )
                            })
                            .when(can_open_file && is_connected, |d| {
                                d.child(
                                    Button::new(SharedString::from(format!(
                                        "changes-file-attach-{file_ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Plus))
                                    .tooltip("Attach file to composer")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        let path = abs_for_attach.clone();
                                        this.chat.update(cx, |chat, cx| {
                                            chat.attach_files(vec![path], cx);
                                        });
                                    })),
                                )
                            }),
                    );

                let mut card = div()
                    .id(("changes-file-card", file_ix))
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(file_header);

                if is_expanded {
                    let mut diff_box = div()
                        .id(("changes-file-diff", file_ix))
                        .bg(cx.theme().background)
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .py_1()
                        .flex()
                        .flex_col()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs();

                    if file.lines.is_empty() {
                        diff_box = diff_box.child(
                            div().px_2().py_1().child(
                                Label::new(if file.is_binary {
                                    "Binary file changed"
                                } else {
                                    "No inline diff lines"
                                })
                                .id(("changes-file-nodiff", file_ix))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                            ),
                        );
                    } else {
                        for (line_ix, line) in file.lines.iter().enumerate() {
                            let (bg, fg) = match line.kind {
                                DiffLineKind::Added => {
                                    (cx.theme().success.opacity(0.14), cx.theme().success)
                                }
                                DiffLineKind::Removed => {
                                    (cx.theme().danger.opacity(0.14), cx.theme().danger)
                                }
                                DiffLineKind::Hunk => {
                                    (cx.theme().info.opacity(0.10), cx.theme().info)
                                }
                                DiffLineKind::Meta => {
                                    (cx.theme().transparent, cx.theme().muted_foreground)
                                }
                                DiffLineKind::Context => {
                                    (cx.theme().transparent, cx.theme().foreground)
                                }
                            };
                            diff_box = diff_box.child(
                                div()
                                    .id(("changes-diff-line", file_ix * 2_000 + line_ix))
                                    .px_2()
                                    .bg(bg)
                                    .text_color(fg)
                                    .whitespace_nowrap()
                                    .child(line.text.clone()),
                            );
                        }
                        if file.truncated {
                            diff_box = diff_box.child(
                                div().px_2().py_1().child(
                                    Label::new("Diff truncated for responsiveness — open full file to view more.")
                                        .id(("changes-file-trunc", file_ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                            );
                        }
                    }

                    card = card.child(diff_box);
                }

                body = body.child(card);
            }
        }

        div()
            .id("dock-changes-panel")
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(body),
            )
    }
}
