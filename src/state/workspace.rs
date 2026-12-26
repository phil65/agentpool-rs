//! Unified multi-pane / tabbed workspace dock state (`DockLayout<PaneId>` + `PaneGroup`).
//!
//! When the workspace has a single pane containing at most one tab, the UI renders zero tab-strip
//! chrome so the default single-session layout looks identical to before. Splitting a pane or
//! opening a second tab reveals a compact `TabStrip` header per pane.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentpool_core::{
    delegation::ConnectionId,
    file_preview::{language_for_path, load_file_preview},
    services::agent::SessionCapabilitiesInfo,
    settings::{
        SavedDockAxis, SavedDockNode, SavedPaneGroup, SavedWorkspaceLayout, SavedWorkspaceTab,
    },
    thread::AcpThread,
};
use rune::{Image, Tx};
use rune_kit::{
    ImageZoom,
    diff::{DiffMode, DiffState, parse as parse_unified_diff},
    shell::{
        DEFAULT_LEAF_SPLIT_RATIO, DEFAULT_OUTER_EDGE_FRACTION, DockAxis, DockDropTarget, DockEdge,
        DockLayout, DockNode, DockOutcome, DockPath, TabDragState, TabReorder,
    },
};

use super::{AppState, ConnectionState, FileViewerState, OpenSessionState};

/// Unique identifier for a leaf pane inside [`WorkspaceDock`].
pub type PaneId = u64;

/// Identifier of the initial root pane created at startup.
pub const INITIAL_PANE_ID: PaneId = 1;

/// In-app drag payload carried from a pane's `TabStrip` or the sessions sidebar into [`Dock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceDragPayload {
    /// A tab dragged from an existing pane. `lone_tab` suppresses no-op self-drops onto its own
    /// pane while still letting tabs from multi-tab panes split off onto their own pane's edges.
    Tab {
        pane_id: PaneId,
        tab_id: u64,
        lone_tab: bool,
    },
    /// A session dragged from the sidebar to open/split directly onto a dock zone or tab strip.
    SidebarSession {
        connection_id: ConnectionId,
        session_id: String,
    },
}

/// Content displayed by a single tab inside a [`PaneGroup`].
pub enum WorkspaceTab {
    Session {
        connection_id: ConnectionId,
        session_id: Option<String>,
        subagent_id: Option<String>,
    },
    File {
        path: PathBuf,
    },
    Media {
        title: String,
        image: Image,
        bytes: Option<Arc<[u8]>>,
        zoom: Box<ImageZoom>,
    },
    Diff {
        title: String,
        patch: String,
        state: Box<DiffState>,
    },
}

fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

impl WorkspaceTab {
    pub fn session(
        connection_id: ConnectionId,
        session_id: Option<String>,
        subagent_id: Option<String>,
    ) -> Self {
        Self::Session {
            connection_id,
            session_id,
            subagent_id,
        }
    }

    pub fn file(path: PathBuf) -> Self {
        Self::File { path }
    }

    pub fn media(title: String, image: Image, bytes: Option<Arc<[u8]>>) -> Self {
        Self::Media {
            title,
            image,
            bytes,
            zoom: Box::new(ImageZoom::new()),
        }
    }

    pub fn diff(title: String, patch: String, mode: DiffMode) -> Self {
        let mut state = DiffState::new(parse_unified_diff(&patch));
        state.set_mode(mode);
        Self::Diff {
            title,
            patch,
            state: Box::new(state),
        }
    }

    pub fn is_session(&self) -> bool {
        matches!(self, Self::Session { .. })
    }

    /// Whether `self` and `other` represent the same workspace resource for tab deduplication.
    pub fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Session {
                    connection_id: c1,
                    session_id: s1,
                    subagent_id: sub1,
                },
                Self::Session {
                    connection_id: c2,
                    session_id: s2,
                    subagent_id: sub2,
                },
            ) => c1 == c2 && s1 == s2 && sub1 == sub2,
            (Self::File { path: p1 }, Self::File { path: p2 }) => same_file_path(p1, p2),
            (
                Self::Media {
                    title: t1,
                    image: i1,
                    ..
                },
                Self::Media {
                    title: t2,
                    image: i2,
                    ..
                },
            ) => t1 == t2 && i1.id() == i2.id(),
            (
                Self::Diff {
                    title: t1,
                    patch: p1,
                    ..
                },
                Self::Diff {
                    title: t2,
                    patch: p2,
                    ..
                },
            ) => t1 == t2 && p1 == p2,
            _ => false,
        }
    }

    /// Creates an independent copy of this tab for splitting into a new pane.
    pub fn duplicate(&self) -> Self {
        match self {
            Self::Session {
                connection_id,
                session_id,
                subagent_id,
            } => Self::session(*connection_id, session_id.clone(), subagent_id.clone()),
            Self::File { path } => Self::file(path.clone()),
            Self::Media {
                title,
                image,
                bytes,
                ..
            } => Self::media(title.clone(), image.clone(), bytes.clone()),
            Self::Diff {
                title,
                patch,
                state,
            } => Self::diff(title.clone(), patch.clone(), state.mode()),
        }
    }
}

/// A tab group owned by one leaf pane in [`WorkspaceDock`].
pub struct PaneGroup {
    pub tabs: Vec<WorkspaceTab>,
    pub active: usize,
    /// Stable monotonic IDs parallel to `tabs` for globally unique `TabStrip` keys.
    pub tab_ids: Vec<u64>,
    pub tab_drag: TabDragState,
    pub strip_width: f32,
    pub transcript_text_width: f32,
    /// Laid-out width of non-session tab content (e.g., `.excalidraw` sizing).
    pub content_width: f32,
}

impl PaneGroup {
    pub fn new(initial: WorkspaceTab, tab_id: u64) -> Self {
        Self {
            tabs: vec![initial],
            active: 0,
            tab_ids: vec![tab_id],
            tab_drag: TabDragState::default(),
            strip_width: 0.0,
            transcript_text_width: 0.0,
            content_width: 0.0,
        }
    }

    pub fn active_tab(&self) -> Option<&WorkspaceTab> {
        self.tabs.get(self.active).or_else(|| self.tabs.first())
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut WorkspaceTab> {
        let idx = self.active.min(self.tabs.len().saturating_sub(1));
        self.tabs.get_mut(idx)
    }

    pub fn active_tab_id(&self) -> Option<u64> {
        self.tab_ids
            .get(self.active)
            .or_else(|| self.tab_ids.first())
            .copied()
    }

    pub fn tab_by_id(&self, id: u64) -> Option<&WorkspaceTab> {
        let idx = self.tab_ids.iter().position(|&tid| tid == id)?;
        self.tabs.get(idx)
    }

    pub fn tab_by_id_mut(&mut self, id: u64) -> Option<&mut WorkspaceTab> {
        let idx = self.tab_ids.iter().position(|&tid| tid == id)?;
        self.tabs.get_mut(idx)
    }

    pub fn tab_strip_key(&self, pane_id: PaneId, index: usize) -> Option<String> {
        self.tab_ids
            .get(index)
            .map(|id| format!("p{pane_id}-t{id}"))
    }

    pub fn active_tab_strip_key(&self, pane_id: PaneId) -> Option<String> {
        self.tab_strip_key(pane_id, self.active)
    }

    pub fn index_of_strip_key(&self, pane_id: PaneId, key: &str) -> Option<usize> {
        let prefix = format!("p{pane_id}-t");
        let id: u64 = key.strip_prefix(&prefix)?.parse().ok()?;
        self.tab_ids.iter().position(|&tid| tid == id)
    }

    pub fn push_tab(&mut self, tab: WorkspaceTab, tab_id: u64) -> usize {
        self.tabs.push(tab);
        self.tab_ids.push(tab_id);
        self.active = self.tabs.len() - 1;
        self.active
    }

    pub fn insert_tab(&mut self, index: usize, tab: WorkspaceTab, tab_id: u64) -> usize {
        let pos = index.min(self.tabs.len());
        self.tabs.insert(pos, tab);
        self.tab_ids.insert(pos, tab_id);
        self.active = pos;
        pos
    }

    /// Removes and returns `(tab, tab_id)` matching `tab_id`, clamping `active`.
    pub fn take_tab_by_id(&mut self, tab_id: u64) -> Option<(WorkspaceTab, u64)> {
        let idx = self.tab_ids.iter().position(|&id| id == tab_id)?;
        let tab = self.tabs.remove(idx);
        let id = self.tab_ids.remove(idx);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if idx < self.active {
            self.active = self.active.saturating_sub(1);
        }
        Some((tab, id))
    }

    /// Removes the tab at `index`, clamping `active`. Returns `true` if the pane is now empty.
    pub fn remove_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return self.tabs.is_empty();
        }
        self.tabs.remove(index);
        if index < self.tab_ids.len() {
            self.tab_ids.remove(index);
        }
        if self.tabs.is_empty() {
            self.active = 0;
            return true;
        }
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if index < self.active {
            self.active = self.active.saturating_sub(1);
        }
        false
    }

    /// Cycles the active tab forward (`delta > 0`) or backward (`delta < 0`) with wrap-around.
    pub fn cycle_active(&mut self, delta: isize) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let len = self.tabs.len() as isize;
        let next = (self.active as isize + delta).rem_euclid(len) as usize;
        if next == self.active {
            return false;
        }
        self.active = next;
        true
    }

    pub fn reorder(&mut self, ev: &TabReorder) {
        if ev.from >= self.tabs.len() || ev.to >= self.tabs.len() || ev.from == ev.to {
            return;
        }
        let tab = self.tabs.remove(ev.from);
        let id = self.tab_ids.remove(ev.from);
        self.tabs.insert(ev.to, tab);
        self.tab_ids.insert(ev.to, id);
        if self.active == ev.from {
            self.active = ev.to;
        } else if ev.from < self.active && self.active <= ev.to {
            self.active -= 1;
        } else if ev.to <= self.active && self.active < ev.from {
            self.active += 1;
        }
    }
}

/// Center workspace split-tree + per-pane tab groups + focus state.
pub struct WorkspaceDock {
    pub layout: DockLayout<PaneId>,
    pub panes: HashMap<PaneId, PaneGroup>,
    pub focused_pane: PaneId,
    next_pane_id: PaneId,
    next_tab_id: u64,
    fallback_drag: TabDragState,
    fallback_zoom: ImageZoom,
    fallback_diff: DiffState,
}

impl WorkspaceDock {
    pub fn new(initial_connection_id: ConnectionId) -> Self {
        let mut panes = HashMap::new();
        panes.insert(
            INITIAL_PANE_ID,
            PaneGroup::new(WorkspaceTab::session(initial_connection_id, None, None), 1),
        );
        Self {
            layout: DockLayout::single(INITIAL_PANE_ID),
            panes,
            focused_pane: INITIAL_PANE_ID,
            next_pane_id: INITIAL_PANE_ID + 1,
            next_tab_id: 2,
            fallback_drag: TabDragState::default(),
            fallback_zoom: ImageZoom::new(),
            fallback_diff: DiffState::new(Vec::new()),
        }
    }

    pub fn pane_count(&self) -> usize {
        self.layout.pane_count()
    }

    /// Whether the entire workspace is in zero-chrome single-pane, single-session-tab mode.
    pub fn is_zero_chrome(&self) -> bool {
        self.pane_count() <= 1
            && self.panes.get(&self.focused_pane).is_none_or(|g| {
                g.tabs.len() <= 1 && g.active_tab().is_none_or(WorkspaceTab::is_session)
            })
    }

    /// Whether `pane_id` should render a tab-strip header bar.
    pub fn show_pane_chrome(&self, pane_id: PaneId) -> bool {
        self.pane_count() > 1
            || self.panes.get(&pane_id).is_some_and(|group| {
                group.tabs.len() > 1 || group.active_tab().is_some_and(|t| !t.is_session())
            })
    }

    pub fn pane(&self, pane_id: PaneId) -> Option<&PaneGroup> {
        self.panes.get(&pane_id)
    }

    pub fn pane_mut(&mut self, pane_id: PaneId) -> Option<&mut PaneGroup> {
        self.panes.get_mut(&pane_id)
    }

    pub fn focused_group(&self) -> Option<&PaneGroup> {
        self.panes.get(&self.focused_pane)
    }

    pub fn focused_group_mut(&mut self) -> Option<&mut PaneGroup> {
        self.panes.get_mut(&self.focused_pane)
    }

    pub fn focused_tab(&self) -> Option<&WorkspaceTab> {
        self.focused_group().and_then(PaneGroup::active_tab)
    }

    pub fn focused_tab_mut(&mut self) -> Option<&mut WorkspaceTab> {
        self.focused_group_mut().and_then(PaneGroup::active_tab_mut)
    }

    pub fn pane_drag_mut(&mut self, pane_id: PaneId) -> &mut TabDragState {
        self.panes
            .get_mut(&pane_id)
            .map_or(&mut self.fallback_drag, |g| &mut g.tab_drag)
    }

    pub fn media_zoom_mut(&mut self, pane_id: PaneId, tab_id: u64) -> &mut ImageZoom {
        let target_pane = if self
            .panes
            .get(&pane_id)
            .and_then(|g| g.tab_by_id(tab_id))
            .is_some_and(|t| matches!(t, WorkspaceTab::Media { .. }))
        {
            Some(pane_id)
        } else {
            self.panes.iter().find_map(|(&pid, g)| {
                g.tab_by_id(tab_id)
                    .is_some_and(|t| matches!(t, WorkspaceTab::Media { .. }))
                    .then_some(pid)
            })
        };
        if let Some(pid) = target_pane
            && let Some(WorkspaceTab::Media { zoom, .. }) = self
                .panes
                .get_mut(&pid)
                .and_then(|g| g.tab_by_id_mut(tab_id))
        {
            return zoom;
        }
        &mut self.fallback_zoom
    }

    pub fn diff_state(&self, pane_id: PaneId, tab_id: u64) -> &DiffState {
        if let Some(WorkspaceTab::Diff { state, .. }) =
            self.panes.get(&pane_id).and_then(|g| g.tab_by_id(tab_id))
        {
            return state;
        }
        for group in self.panes.values() {
            if let Some(WorkspaceTab::Diff { state, .. }) = group.tab_by_id(tab_id) {
                return state;
            }
        }
        &self.fallback_diff
    }

    pub fn diff_state_mut(&mut self, pane_id: PaneId, tab_id: u64) -> &mut DiffState {
        let target_pane = if self
            .panes
            .get(&pane_id)
            .and_then(|g| g.tab_by_id(tab_id))
            .is_some_and(|t| matches!(t, WorkspaceTab::Diff { .. }))
        {
            Some(pane_id)
        } else {
            self.panes.iter().find_map(|(&pid, g)| {
                g.tab_by_id(tab_id)
                    .is_some_and(|t| matches!(t, WorkspaceTab::Diff { .. }))
                    .then_some(pid)
            })
        };
        if let Some(pid) = target_pane
            && let Some(WorkspaceTab::Diff { state, .. }) = self
                .panes
                .get_mut(&pid)
                .and_then(|g| g.tab_by_id_mut(tab_id))
        {
            return state;
        }
        &mut self.fallback_diff
    }

    /// Steps any active `ImageZoom` spring glides across open `Media` tabs.
    pub fn poll_media_zooms(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        for group in self.panes.values_mut() {
            for tab in &mut group.tabs {
                if let WorkspaceTab::Media { zoom, .. } = tab
                    && zoom.gliding()
                    && zoom.poll(now, tx)
                {
                    changed = true;
                }
            }
        }
        changed
    }

    /// Finds the first `(pane_id, tab_index)` matching `target` across all panes in layout order.
    pub fn find_tab(&self, target: &WorkspaceTab) -> Option<(PaneId, usize)> {
        for &pid in self.layout.panes() {
            if let Some(group) = self.panes.get(&pid)
                && let Some(idx) = group.tabs.iter().position(|t| t.same_identity(target))
            {
                return Some((pid, idx));
            }
        }
        None
    }

    fn alloc_pane_id(&mut self) -> PaneId {
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        id
    }

    fn alloc_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    /// Splits `target_pane` along `axis` (placing the new pane on the right or bottom) with `tab`,
    /// focuses the new pane, and returns its [`PaneId`].
    pub fn split_pane(&mut self, target_pane: PaneId, axis: DockAxis, tab: WorkspaceTab) -> PaneId {
        let _ = self.layout.restore();
        let new_id = self.alloc_pane_id();
        let tab_id = self.alloc_tab_id();
        self.panes.insert(new_id, PaneGroup::new(tab, tab_id));
        let edge = match axis {
            DockAxis::Horizontal => DockEdge::Right,
            DockAxis::Vertical => DockEdge::Bottom,
        };
        if self.layout.contains(&target_pane) {
            self.layout
                .dock_at_leaf(new_id, &target_pane, edge, DEFAULT_LEAF_SPLIT_RATIO);
        } else {
            self.layout.set_root(new_id);
        }
        self.focused_pane = new_id;
        new_id
    }

    /// Whether any pane is currently maximized.
    pub fn is_maximized(&self) -> bool {
        self.layout.maximized().is_some()
    }

    /// Whether `pane_id` is currently the maximized pane.
    pub fn is_pane_maximized(&self, pane_id: PaneId) -> bool {
        self.layout.is_maximized(&pane_id)
    }

    /// Toggle maximize on `pane_id` (only maximizes when at least 2 panes exist).
    pub fn toggle_maximize(&mut self, pane_id: PaneId) -> bool {
        if self.layout.is_maximized(&pane_id) {
            self.layout.restore();
            self.focused_pane = pane_id;
            return true;
        }
        if self.pane_count() <= 1 {
            return false;
        }
        if self.layout.maximize(pane_id) {
            self.focused_pane = pane_id;
            return true;
        }
        false
    }

    /// Restore any maximized pane back to the full split tree.
    pub fn restore_maximized(&mut self) -> bool {
        if let Some(id) = self.layout.restore() {
            self.focused_pane = id;
            true
        } else {
            false
        }
    }

    /// Inserts `tab` into `pane_id` at `insert_at` (or appends), deduplicating identical tabs.
    pub fn insert_new_tab_in_pane(
        &mut self,
        pane_id: PaneId,
        tab: WorkspaceTab,
        insert_at: Option<usize>,
    ) -> bool {
        let tab_id = self.alloc_tab_id();
        let Some(group) = self.panes.get_mut(&pane_id) else {
            return false;
        };
        if let Some(existing) = group.tabs.iter().position(|t| t.same_identity(&tab)) {
            group.active = existing;
            self.focused_pane = pane_id;
            return true;
        }
        match insert_at {
            Some(pos) => {
                group.insert_tab(pos, tab, tab_id);
            }
            None => {
                group.push_tab(tab, tab_id);
            }
        }
        self.focused_pane = pane_id;
        true
    }

    /// Moves `(src_pane, tab_id)` into `dst_pane` at `insert_at` (reordering if `src == dst`).
    pub fn move_tab_to_pane(
        &mut self,
        src_pane: PaneId,
        tab_id: u64,
        dst_pane: PaneId,
        insert_at: Option<usize>,
    ) -> bool {
        if !self.panes.contains_key(&dst_pane) {
            return false;
        }
        if src_pane == dst_pane {
            let Some(group) = self.panes.get_mut(&src_pane) else {
                return false;
            };
            let Some(from) = group.tab_ids.iter().position(|&id| id == tab_id) else {
                return false;
            };
            let Some(raw_to) = insert_at else {
                group.active = from;
                self.focused_pane = src_pane;
                return false;
            };
            let mut target = raw_to.min(group.tabs.len());
            if target > from {
                target = target.saturating_sub(1);
            }
            let target = target.min(group.tabs.len().saturating_sub(1));
            if from == target {
                group.active = from;
                return false;
            }
            let tab = group.tabs.remove(from);
            let id = group.tab_ids.remove(from);
            group.tabs.insert(target, tab);
            group.tab_ids.insert(target, id);
            group.active = target;
            self.focused_pane = src_pane;
            return true;
        }

        let Some((tab, taken_id)) = self
            .panes
            .get_mut(&src_pane)
            .and_then(|g| g.take_tab_by_id(tab_id))
        else {
            return false;
        };
        let src_empty = self.panes.get(&src_pane).is_some_and(|g| g.tabs.is_empty());
        if src_empty {
            let _ = self.layout.restore();
            self.layout.remove(&src_pane);
            self.panes.remove(&src_pane);
        }

        if let Some(dst) = self.panes.get_mut(&dst_pane) {
            if let Some(existing) = dst.tabs.iter().position(|t| t.same_identity(&tab)) {
                dst.active = existing;
            } else if let Some(pos) = insert_at {
                dst.insert_tab(pos, tab, taken_id);
            } else {
                dst.push_tab(tab, taken_id);
            }
            self.focused_pane = dst_pane;
            true
        } else {
            false
        }
    }

    /// Applies a drag-and-drop of `(src_pane, tab_id)` onto a resolved [`DockDropTarget`].
    pub fn dock_tab_at(
        &mut self,
        src_pane: PaneId,
        tab_id: u64,
        target: &DockDropTarget<PaneId>,
    ) -> bool {
        let Some(src_tab_count) = self.panes.get(&src_pane).map(|g| g.tabs.len()) else {
            return false;
        };
        match target {
            DockDropTarget::Leaf {
                pane: dst_pane,
                edge: DockEdge::Center,
            } => {
                if src_pane == *dst_pane {
                    return false;
                }
                self.move_tab_to_pane(src_pane, tab_id, *dst_pane, None)
            }
            DockDropTarget::Leaf {
                pane: dst_pane,
                edge,
            } => {
                if src_tab_count <= 1 {
                    if src_pane == *dst_pane {
                        return false;
                    }
                    let _ = self.layout.restore();
                    let outcome =
                        self.layout
                            .apply_drop(src_pane, target, DEFAULT_LEAF_SPLIT_RATIO);
                    if outcome != DockOutcome::NoOp {
                        self.focused_pane = src_pane;
                        return true;
                    }
                    return false;
                }
                let Some((tab, taken_id)) = self
                    .panes
                    .get_mut(&src_pane)
                    .and_then(|g| g.take_tab_by_id(tab_id))
                else {
                    return false;
                };
                let _ = self.layout.restore();
                let new_id = self.alloc_pane_id();
                self.panes.insert(new_id, PaneGroup::new(tab, taken_id));
                self.layout
                    .dock_at_leaf(new_id, dst_pane, *edge, DEFAULT_LEAF_SPLIT_RATIO);
                self.focused_pane = new_id;
                true
            }
            DockDropTarget::Outer(edge) => {
                if src_tab_count <= 1 {
                    if self.pane_count() <= 1 {
                        return false;
                    }
                    let _ = self.layout.restore();
                    let outcome =
                        self.layout
                            .apply_drop(src_pane, target, DEFAULT_OUTER_EDGE_FRACTION);
                    if outcome != DockOutcome::NoOp {
                        self.focused_pane = src_pane;
                        return true;
                    }
                    return false;
                }
                let Some((tab, taken_id)) = self
                    .panes
                    .get_mut(&src_pane)
                    .and_then(|g| g.take_tab_by_id(tab_id))
                else {
                    return false;
                };
                let _ = self.layout.restore();
                let new_id = self.alloc_pane_id();
                self.panes.insert(new_id, PaneGroup::new(tab, taken_id));
                self.layout
                    .dock_at_root(new_id, *edge, DEFAULT_OUTER_EDGE_FRACTION);
                self.focused_pane = new_id;
                true
            }
            DockDropTarget::Empty => false,
        }
    }

    /// Docks a newly created `tab` (e.g. from a sidebar session drag) onto `target`.
    pub fn dock_new_tab_at(&mut self, tab: WorkspaceTab, target: &DockDropTarget<PaneId>) -> bool {
        match target {
            DockDropTarget::Leaf {
                pane: dst_pane,
                edge: DockEdge::Center,
            } => self.insert_new_tab_in_pane(*dst_pane, tab, None),
            DockDropTarget::Leaf {
                pane: dst_pane,
                edge,
            } => {
                let _ = self.layout.restore();
                let new_id = self.alloc_pane_id();
                let tab_id = self.alloc_tab_id();
                self.panes.insert(new_id, PaneGroup::new(tab, tab_id));
                if self.layout.contains(dst_pane) {
                    self.layout
                        .dock_at_leaf(new_id, dst_pane, *edge, DEFAULT_LEAF_SPLIT_RATIO);
                } else {
                    self.layout.set_root(new_id);
                }
                self.focused_pane = new_id;
                true
            }
            DockDropTarget::Outer(edge) => {
                let _ = self.layout.restore();
                let new_id = self.alloc_pane_id();
                let tab_id = self.alloc_tab_id();
                self.panes.insert(new_id, PaneGroup::new(tab, tab_id));
                self.layout
                    .dock_at_root(new_id, *edge, DEFAULT_OUTER_EDGE_FRACTION);
                self.focused_pane = new_id;
                true
            }
            DockDropTarget::Empty => {
                let _ = self.layout.restore();
                let new_id = self.alloc_pane_id();
                let tab_id = self.alloc_tab_id();
                self.panes.insert(new_id, PaneGroup::new(tab, tab_id));
                self.layout.set_root(new_id);
                self.focused_pane = new_id;
                true
            }
        }
    }

    /// Adds `tab` to `pane_id` (or focuses an already-present identical tab) and returns its index.
    pub fn open_tab_in_pane(&mut self, pane_id: PaneId, tab: WorkspaceTab) -> Option<usize> {
        let tab_id = self.alloc_tab_id();
        let group = self.panes.get_mut(&pane_id)?;
        if let Some(existing) = group.tabs.iter().position(|t| t.same_identity(&tab)) {
            group.active = existing;
            self.focused_pane = pane_id;
            return Some(existing);
        }
        let idx = group.push_tab(tab, tab_id);
        self.focused_pane = pane_id;
        Some(idx)
    }

    /// Closes tab `index` inside `pane_id`. If it was the pane's last tab and another pane exists,
    /// closes the pane and moves focus to a surviving pane. Never removes the last remaining pane.
    pub fn close_tab(&mut self, pane_id: PaneId, index: usize) -> bool {
        let Some(tab_count) = self.panes.get(&pane_id).map(|g| g.tabs.len()) else {
            return false;
        };
        if tab_count > 1 {
            if let Some(group) = self.panes.get_mut(&pane_id) {
                group.remove_tab(index);
            }
            return true;
        }
        self.close_pane(pane_id)
    }

    /// Closes `pane_id` if at least one other pane remains.
    pub fn close_pane(&mut self, pane_id: PaneId) -> bool {
        if self.pane_count() <= 1 {
            return false;
        }
        let removed = self.layout.remove(&pane_id);
        self.panes.remove(&pane_id);
        if (self.focused_pane == pane_id || !self.panes.contains_key(&self.focused_pane))
            && let Some(next) = self.layout.panes().first().copied().copied()
        {
            self.focused_pane = next;
        }
        removed
    }

    pub fn set_ratio(&mut self, path: &DockPath, ratio: f32) {
        self.layout.set_ratio(path, ratio);
    }

    pub fn reset_ratio(&mut self, path: &DockPath) {
        self.layout.reset_ratio(path);
    }
}

/// Concrete render & action target for a single workspace pane displaying a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneTarget {
    pub pane_id: PaneId,
    pub connection_id: ConnectionId,
    pub session_id: Option<String>,
    pub subagent_id: Option<String>,
}

impl PaneTarget {
    /// Returns a globally unique Rune element / memo / scroll key scoped to this pane.
    ///
    /// The initial pane (`pane_id == INITIAL_PANE_ID`) keeps unprefixed keys so single-pane
    /// identity, scroll offsets, and focus are preserved across splits without remounting.
    pub fn key(&self, base: &str) -> String {
        if self.pane_id == INITIAL_PANE_ID {
            base.to_string()
        } else {
            format!("p{}-{base}", self.pane_id)
        }
    }

    pub fn connection<'a>(&self, s: &'a AppState) -> &'a ConnectionState {
        s.connections
            .iter()
            .find(|c| c.id == self.connection_id)
            .unwrap_or_else(|| s.active_connection())
    }

    pub fn connection_mut<'a>(&self, s: &'a mut AppState) -> &'a mut ConnectionState {
        if let Some(idx) = s
            .connections
            .iter()
            .position(|c| c.id == self.connection_id)
        {
            return &mut s.connections[idx];
        }
        s.active_connection_mut()
    }

    pub fn session<'a>(&self, s: &'a AppState) -> &'a OpenSessionState {
        let conn = self.connection(s);
        if let Some(sid) = self.session_id.as_deref() {
            return conn
                .open_sessions
                .get(sid)
                .unwrap_or(&conn.fallback_session);
        }
        conn.active_session()
    }

    pub fn session_mut<'a>(&self, s: &'a mut AppState) -> &'a mut OpenSessionState {
        let conn = self.connection_mut(s);
        if let Some(sid) = self.session_id.as_deref() {
            if conn.open_sessions.contains_key(sid) {
                return conn.open_sessions.get_mut(sid).expect("checked");
            }
            return &mut conn.fallback_session;
        }
        conn.active_session_mut()
    }

    /// Whether both show the same session, also in different panes.
    pub fn is_same_session(&self, other: &Self) -> bool {
        self.connection_id == other.connection_id && self.session_id == other.session_id
    }

    pub fn effective_session_id<'a>(&'a self, s: &'a AppState) -> Option<&'a str> {
        self.session_id
            .as_deref()
            .or_else(|| self.connection(s).active_session_id.as_deref())
    }

    pub fn effective_subagent_id<'a>(&'a self, s: &'a AppState) -> Option<&'a str> {
        if let Some(sub) = self.subagent_id.as_deref() {
            return Some(sub);
        }
        if s.workspace.is_zero_chrome() && self.pane_id == s.workspace.focused_pane {
            return self.session(s).viewed_subagent_id.as_deref();
        }
        None
    }

    pub fn thread<'a>(&self, s: &'a AppState) -> &'a AcpThread {
        self.session(s).thread_for(self.effective_subagent_id(s))
    }

    pub fn scroll_key(&self, s: &AppState) -> String {
        let base = self
            .session(s)
            .transcript_scroll_key_for(self.effective_subagent_id(s));
        self.key(&base)
    }

    pub fn cwd(&self, s: &AppState) -> PathBuf {
        let conn = self.connection(s);
        let sess = self.session(s);
        if let Some(dir) = sess.thread.cwd() {
            return dir.to_path_buf();
        }
        if let Some(sid) = self.effective_session_id(s)
            && let Some(summary) = conn.session_list.find(sid)
        {
            return summary.cwd.clone();
        }
        conn.cwd.clone()
    }

    pub fn is_connected(&self, s: &AppState) -> bool {
        let conn = self.connection(s);
        conn.is_connected() && self.effective_session_id(s).is_some()
    }

    pub fn text_width(&self, s: &AppState) -> f32 {
        s.workspace
            .pane(self.pane_id)
            .map(|g| g.transcript_text_width)
            .filter(|&w| w > 0.0)
            .unwrap_or(s.transcript_text_width)
    }
}

impl AppState {
    // -------------------------------------------------------------------------
    // Workspace Dock & Tab orchestration
    // -------------------------------------------------------------------------

    /// Resolves the active [`PaneTarget`] for `pane_id`, falling back to the active connection.
    pub fn pane_target(&self, pane_id: PaneId) -> PaneTarget {
        if let Some(group) = self.workspace.pane(pane_id)
            && let Some(WorkspaceTab::Session {
                connection_id,
                session_id,
                subagent_id,
            }) = group.active_tab()
        {
            return PaneTarget {
                pane_id,
                connection_id: *connection_id,
                session_id: session_id.clone(),
                subagent_id: subagent_id.clone(),
            };
        }
        PaneTarget {
            pane_id,
            connection_id: self.active_connection_id,
            session_id: self.active_connection().active_session_id.clone(),
            subagent_id: self.active_session().viewed_subagent_id.clone(),
        }
    }

    /// Whether the connection and the session of `target` are still there.
    pub fn is_session_open(&self, target: &PaneTarget) -> bool {
        self.connections.iter().any(|c| {
            c.id == target.connection_id
                && target
                    .session_id
                    .as_ref()
                    .is_some_and(|sid| c.open_sessions.contains_key(sid))
        })
    }

    pub fn focused_pane_target(&self) -> PaneTarget {
        self.pane_target(self.workspace.focused_pane)
    }

    /// Updates `active_connection_id`, `conn.active_session_id`, and `viewed_subagent_id`
    /// from the currently focused pane's active tab so toolbar, sidebar, and global shortcuts stay
    /// coherent.
    pub fn sync_active_from_focused_pane(&mut self) {
        let Some((connection_id, session_id, subagent_id)) =
            self.workspace.focused_tab().and_then(|tab| match tab {
                WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    subagent_id,
                } => Some((*connection_id, session_id.clone(), subagent_id.clone())),
                _ => None,
            })
        else {
            return;
        };
        if !self.connections.iter().any(|c| c.id == connection_id) {
            return;
        }
        self.active_connection_id = connection_id;
        if let Some(sid) = &session_id {
            self.load_lost_session(connection_id, sid);
        }
        if let Some(profile_id) = self.active_connection().active_profile_id.clone() {
            self.selected_profile_id = Some(profile_id);
        }
        if let Some(conn) = self.connection_mut(connection_id) {
            if let Some(sid) = session_id {
                conn.active_session_id = Some(sid.clone());
                if let Some(sess) = conn.open_sessions.get_mut(&sid) {
                    sess.has_unread = false;
                    sess.viewed_subagent_id = subagent_id;
                }
            } else if conn.open_sessions.is_empty() {
                conn.active_session_id = None;
            }
        }
        self.follow_session_folder();
        self.sync_workspace_mcp_snapshot();
    }

    /// Places a session tab in the focused session pane (or an existing session pane if the
    /// currently focused tab is a `File` / `Media` / `Diff` tab, avoiding clobbering it).
    pub fn set_active_session_tab(
        &mut self,
        connection_id: ConnectionId,
        session_id: Option<String>,
        subagent_id: Option<String>,
    ) {
        let new_tab = WorkspaceTab::session(connection_id, session_id, subagent_id);
        if self
            .workspace
            .focused_tab()
            .is_some_and(WorkspaceTab::is_session)
        {
            if let Some(tab) = self.workspace.focused_tab_mut() {
                *tab = new_tab;
            }
            return;
        }
        if let Some(session_pane) =
            self.workspace
                .layout
                .panes()
                .into_iter()
                .copied()
                .find(|&pid| {
                    self.workspace
                        .pane(pid)
                        .and_then(PaneGroup::active_tab)
                        .is_some_and(WorkspaceTab::is_session)
                })
        {
            if let Some(tab) = self
                .workspace
                .pane_mut(session_pane)
                .and_then(PaneGroup::active_tab_mut)
            {
                *tab = new_tab;
            }
            self.workspace.focused_pane = session_pane;
            return;
        }
        let focused = self.workspace.focused_pane;
        self.workspace.open_tab_in_pane(focused, new_tab);
    }

    /// Updates the focused pane's active session tab to match `active_connection_id`,
    /// `conn.active_session_id`, and `viewed_subagent_id`.
    pub fn sync_focused_pane_from_active(&mut self) {
        let connection_id = self.active_connection_id;
        let conn = self.active_connection();
        let session_id = conn.active_session_id.clone();
        let subagent_id = conn.active_session().viewed_subagent_id.clone();
        self.set_active_session_tab(connection_id, session_id, subagent_id);
        self.follow_session_folder();
    }

    /// Resets the workspace dock to a single pane showing the active connection/session.
    pub fn reset_workspace_dock(&mut self) {
        let connection_id = self.active_connection_id;
        let conn = self.active_connection();
        let session_id = conn.active_session_id.clone();
        let subagent_id = conn.active_session().viewed_subagent_id.clone();
        self.workspace = WorkspaceDock::new(connection_id);
        if let Some(tab) = self.workspace.focused_tab_mut() {
            *tab = WorkspaceTab::session(connection_id, session_id, subagent_id);
        }
    }

    pub fn focus_pane(&mut self, pane_id: PaneId) {
        if !self.workspace.panes.contains_key(&pane_id) {
            return;
        }
        self.workspace.focused_pane = pane_id;
        if let Some(w) = self
            .workspace
            .pane(pane_id)
            .map(|g| g.transcript_text_width)
            .filter(|&w| w > 0.0)
        {
            self.transcript_text_width = w;
        }
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
    }

    pub fn select_pane_tab(&mut self, pane_id: PaneId, index: usize) {
        if let Some(group) = self.workspace.pane_mut(pane_id)
            && index < group.tabs.len()
        {
            group.active = index;
        }
        self.focus_pane(pane_id);
    }

    pub fn select_pane_tab_by_key(&mut self, pane_id: PaneId, key: &str) {
        if let Some(index) = self
            .workspace
            .pane(pane_id)
            .and_then(|g| g.index_of_strip_key(pane_id, key))
        {
            self.select_pane_tab(pane_id, index);
        }
    }

    /// Cycles the active tab inside the focused pane by `delta` (`+1` next, `-1` previous).
    pub fn cycle_tab_in_focused_pane(&mut self, delta: isize) -> bool {
        let changed = self
            .workspace
            .focused_group_mut()
            .is_some_and(|g| g.cycle_active(delta));
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
        changed
    }

    pub fn close_pane_tab(&mut self, pane_id: PaneId, index: usize) -> bool {
        let changed = self.workspace.close_tab(pane_id, index);
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
        changed
    }

    pub fn close_pane_tab_by_key(&mut self, pane_id: PaneId, key: &str) -> bool {
        if let Some(index) = self
            .workspace
            .pane(pane_id)
            .and_then(|g| g.index_of_strip_key(pane_id, key))
        {
            return self.close_pane_tab(pane_id, index);
        }
        false
    }

    pub fn close_active_tab_in_focused_pane(&mut self) -> bool {
        let pane_id = self.workspace.focused_pane;
        let active = self.workspace.pane(pane_id).map_or(0, |g| g.active);
        self.close_pane_tab(pane_id, active)
    }

    pub fn close_workspace_pane(&mut self, pane_id: PaneId) -> bool {
        let changed = self.workspace.close_pane(pane_id);
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
        changed
    }

    /// Splits `target_pane` along `axis` with a copy of its active tab (or the current session).
    pub fn split_pane(&mut self, target_pane: PaneId, axis: DockAxis) -> PaneId {
        let tab = self
            .workspace
            .pane(target_pane)
            .and_then(PaneGroup::active_tab)
            .map(WorkspaceTab::duplicate)
            .unwrap_or_else(|| {
                WorkspaceTab::session(
                    self.active_connection_id,
                    self.active_connection().active_session_id.clone(),
                    None,
                )
            });
        let new_id = self.workspace.split_pane(target_pane, axis, tab);
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
        new_id
    }

    pub fn split_focused_pane(&mut self, axis: DockAxis) -> PaneId {
        self.split_pane(self.workspace.focused_pane, axis)
    }

    /// Opens a side-by-side split pane with a fresh session tab and starts a new session
    /// when the active connection is connected.
    pub fn create_new_session_in_split(&mut self) -> PaneId {
        let focused = self.workspace.focused_pane;
        let conn_id = self.active_connection_id;
        let new_id = self.workspace.split_pane(
            focused,
            DockAxis::Horizontal,
            WorkspaceTab::session(conn_id, None, None),
        );
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
        if self.active_connection().is_connected() {
            self.create_new_session();
        }
        new_id
    }

    /// Appends a fresh session tab to `pane_id` and starts a new session when connected.
    pub fn create_new_session_in_tab(&mut self, pane_id: PaneId) {
        self.focus_pane(pane_id);
        let conn_id = self.active_connection_id;
        let tab_id = self.workspace.alloc_tab_id();
        if let Some(group) = self.workspace.pane_mut(pane_id) {
            group.push_tab(WorkspaceTab::session(conn_id, None, None), tab_id);
        }
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
        if self.active_connection().is_connected() {
            self.create_new_session();
        }
    }

    pub fn toggle_maximize_pane(&mut self, pane_id: PaneId) -> bool {
        let changed = self.workspace.toggle_maximize(pane_id);
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
        changed
    }

    pub fn toggle_maximize_focused_pane(&mut self) -> bool {
        self.toggle_maximize_pane(self.workspace.focused_pane)
    }

    pub fn restore_maximized_pane(&mut self) -> bool {
        let changed = self.workspace.restore_maximized();
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
        changed
    }

    /// Focuses the 0-indexed visible pane in layout order (`Cmd/Ctrl+1..=9`).
    pub fn focus_pane_by_index(&mut self, index: usize) -> bool {
        let pane_id = self.workspace.layout.panes().get(index).copied().copied();
        if let Some(pid) = pane_id {
            self.focus_pane(pid);
            true
        } else {
            false
        }
    }

    /// Handles a drag-and-drop payload released onto the [`Dock`] surface.
    pub fn handle_workspace_drop(
        &mut self,
        payload: &WorkspaceDragPayload,
        target: DockDropTarget<PaneId>,
    ) {
        let changed = match payload {
            WorkspaceDragPayload::Tab {
                pane_id, tab_id, ..
            } => self.workspace.dock_tab_at(*pane_id, *tab_id, &target),
            WorkspaceDragPayload::SidebarSession {
                connection_id,
                session_id,
            } => {
                self.ensure_session_loaded(*connection_id, session_id);
                let tab = WorkspaceTab::session(*connection_id, Some(session_id.clone()), None);
                self.workspace.dock_new_tab_at(tab, &target)
            }
        };
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
    }

    /// Handles a drag-and-drop payload released onto `dst_pane`'s `TabStrip`.
    pub fn handle_tab_strip_drop(
        &mut self,
        dst_pane: PaneId,
        payload: &WorkspaceDragPayload,
        slot: Option<usize>,
    ) {
        let changed = match payload {
            WorkspaceDragPayload::Tab {
                pane_id, tab_id, ..
            } => self
                .workspace
                .move_tab_to_pane(*pane_id, *tab_id, dst_pane, slot),
            WorkspaceDragPayload::SidebarSession {
                connection_id,
                session_id,
            } => {
                self.ensure_session_loaded(*connection_id, session_id);
                let tab = WorkspaceTab::session(*connection_id, Some(session_id.clone()), None);
                self.workspace.insert_new_tab_in_pane(dst_pane, tab, slot)
            }
        };
        if changed {
            self.sync_active_from_focused_pane();
            self.save_workspace_layout();
        }
    }

    /// Ensures `(connection_id, session_id)` is open or resuming on its connection without
    /// replacing another pane's view.
    fn ensure_session_loaded(&mut self, connection_id: ConnectionId, session_id: &str) {
        let Some(conn) = self.connections.iter().find(|c| c.id == connection_id) else {
            return;
        };
        if conn.open_sessions.contains_key(session_id) {
            return;
        }
        let summary = conn.session_list.find(session_id);
        let title = summary.and_then(|s| s.title.clone());
        let cwd = summary.map(|s| s.cwd.clone());
        let request = self.resume_request(conn, session_id);
        if let Some(conn) = self.connection_mut(connection_id) {
            // Seed a placeholder open session so the split pane renders immediately while resuming.
            let caps: SessionCapabilitiesInfo = conn.capabilities.clone();
            let connected = conn.is_connected();
            let placeholder = conn
                .open_sessions
                .entry(session_id.to_string())
                .or_insert_with(|| OpenSessionState::to_load(session_id, caps, cwd, connected));
            if connected {
                placeholder.thread.apply_event(
                    &agentpool_core::services::agent::AgentEvent::SessionResuming {
                        session_id: session_id.to_string(),
                        title,
                    },
                );
                conn.record_outgoing("session/resume", session_id);
                conn.send(request);
            }
        }
    }

    /// Opens `(connection_id, session_id)` in a side-by-side horizontal split pane.
    pub fn open_session_in_split(
        &mut self,
        connection_id: ConnectionId,
        session_id: String,
    ) -> PaneId {
        if !self.connections.iter().any(|c| c.id == connection_id) {
            return self.workspace.focused_pane;
        }
        self.ensure_session_loaded(connection_id, &session_id);
        let target_tab = WorkspaceTab::session(connection_id, Some(session_id), None);
        // If another pane already shows this exact tab, focus it instead of creating a duplicate.
        let focused = self.workspace.focused_pane;
        if let Some(existing_pane) =
            self.workspace
                .layout
                .panes()
                .into_iter()
                .copied()
                .find(|&pid| {
                    pid != focused
                        && self
                            .workspace
                            .pane(pid)
                            .and_then(PaneGroup::active_tab)
                            .is_some_and(|t| t.same_identity(&target_tab))
                })
        {
            self.focus_pane(existing_pane);
            return existing_pane;
        }
        let new_id = self
            .workspace
            .split_pane(focused, DockAxis::Horizontal, target_tab);
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
        new_id
    }

    /// Opens `(connection_id, session_id)` in a new tab inside the focused pane.
    pub fn open_session_in_new_tab(&mut self, connection_id: ConnectionId, session_id: String) {
        if !self.connections.iter().any(|c| c.id == connection_id) {
            return;
        }
        self.ensure_session_loaded(connection_id, &session_id);
        let pane_id = self.workspace.focused_pane;
        let tab = WorkspaceTab::session(connection_id, Some(session_id), None);
        self.workspace.open_tab_in_pane(pane_id, tab);
        self.sync_active_from_focused_pane();
        self.save_workspace_layout();
    }

    /// Loads `path` into `self.file_previews` (off-thread via `WorkerRuntime` when running live,
    /// or synchronously in headless/test mode without a worker runtime).
    pub fn ensure_file_preview_loaded(&mut self, path: &Path, force_reload: bool) {
        if !force_reload
            && let Some(existing) = self.file_previews.get(path)
            && (!existing.loading || self.runtime.is_some())
        {
            return;
        }
        let lang = language_for_path(path);
        if let Some(rt) = &self.runtime {
            // The content on screen stays there until the new one is loaded.
            let has_content = |v: &FileViewerState| v.content.is_some();
            if !self.file_previews.get(path).is_some_and(has_content) {
                self.file_previews.insert(
                    path.to_path_buf(),
                    FileViewerState {
                        path: path.to_path_buf(),
                        language: lang,
                        content: None,
                        truncated: false,
                        error: None,
                        loading: true,
                    },
                );
            }
            rt.load_file_preview(path.to_path_buf());
        } else {
            let state = match load_file_preview(path) {
                Ok((content, truncated)) => FileViewerState {
                    path: path.to_path_buf(),
                    language: lang,
                    content: Some(content),
                    truncated,
                    error: None,
                    loading: false,
                },
                Err(err) => FileViewerState {
                    path: path.to_path_buf(),
                    language: lang,
                    content: None,
                    truncated: false,
                    error: Some(err),
                    loading: false,
                },
            };
            self.file_previews.insert(path.to_path_buf(), state);
        }
    }

    /// Force-reloads `path` from disk into `self.file_previews` (and `self.file_viewer` if active).
    pub fn reload_file_preview(&mut self, path: PathBuf) {
        self.ensure_file_preview_loaded(&path, true);
        if self
            .file_viewer
            .as_ref()
            .is_some_and(|v| same_file_path(&v.path, &path))
        {
            self.file_viewer = self.file_previews.get(&path).cloned();
        }
    }

    /// Reload the files open in workspace tabs, which an agent may have changed.
    pub(super) fn refresh_open_files(&mut self) {
        let paths: HashSet<PathBuf> = self
            .workspace
            .panes
            .values()
            .flat_map(|group| &group.tabs)
            .filter_map(|tab| match tab {
                WorkspaceTab::File { path } => Some(path.clone()),
                _ => None,
            })
            .collect();
        for path in paths {
            self.reload_file_preview(path);
        }
    }

    /// Shared placement/deduplication helper for `File`, `Media`, and `Diff` workspace tabs.
    fn open_artifact_tab(&mut self, tab: WorkspaceTab, in_split: bool) -> PaneId {
        if let Some((existing_pane, tab_idx)) = self.workspace.find_tab(&tab) {
            self.select_pane_tab(existing_pane, tab_idx);
            return existing_pane;
        }
        let focused = self.workspace.focused_pane;
        let target_pane = if in_split {
            if self.workspace.pane_count() <= 1 {
                self.workspace
                    .split_pane(focused, DockAxis::Horizontal, tab)
            } else {
                // Prefer opening alongside the chat in an existing non-session pane, or another pane
                // if the focused pane is a chat session, falling back to the focused pane.
                let dest = if self
                    .workspace
                    .pane(focused)
                    .and_then(PaneGroup::active_tab)
                    .is_some_and(|t| !t.is_session())
                {
                    focused
                } else if let Some(non_session_pane) = self
                    .workspace
                    .layout
                    .panes()
                    .into_iter()
                    .copied()
                    .find(|&pid| {
                        self.workspace
                            .pane(pid)
                            .and_then(PaneGroup::active_tab)
                            .is_some_and(|t| !t.is_session())
                    })
                {
                    non_session_pane
                } else {
                    self.workspace
                        .layout
                        .panes()
                        .into_iter()
                        .copied()
                        .find(|&pid| pid != focused)
                        .unwrap_or(focused)
                };
                self.workspace.open_tab_in_pane(dest, tab);
                dest
            }
        } else {
            self.workspace.open_tab_in_pane(focused, tab);
            focused
        };
        self.save_workspace_layout();
        target_pane
    }

    /// Opens `path` inside a workspace `File` tab (deduplicating across all panes by canonical or
    /// exact path) and loads its current content.
    pub fn open_file_in_tab(&mut self, path: PathBuf, in_split: bool) -> PaneId {
        let tab = WorkspaceTab::file(path.clone());
        // Reuse the existing tab's key path if already open so `file_previews` stays unified.
        let canonical_key = if let Some((existing_pane, tab_idx)) = self.workspace.find_tab(&tab)
            && let Some(WorkspaceTab::File { path: existing }) = self
                .workspace
                .pane(existing_pane)
                .and_then(|g| g.tabs.get(tab_idx))
        {
            existing.clone()
        } else {
            path
        };
        self.ensure_file_preview_loaded(&canonical_key, true);
        if let Some(viewer) = self.file_previews.get(&canonical_key).cloned() {
            self.file_viewer = Some(viewer);
        }
        self.open_artifact_tab(WorkspaceTab::file(canonical_key), in_split)
    }

    /// Opens an interactive zoomable/pannable `Media` tab in the workspace.
    pub fn open_media_in_tab(
        &mut self,
        title: String,
        image: Image,
        bytes: Option<Arc<[u8]>>,
        in_split: bool,
    ) -> PaneId {
        self.open_artifact_tab(WorkspaceTab::media(title, image, bytes), in_split)
    }

    /// Opens a full-height unified/split `Diff` tab in the workspace.
    pub fn open_diff_in_tab(&mut self, title: String, patch: String, in_split: bool) -> PaneId {
        let mode = self.active_session().diff_mode;
        self.open_artifact_tab(WorkspaceTab::diff(title, patch, mode), in_split)
    }

    /// Rebinds any workspace tab targeting `old_conn_id` after that connection is closed.
    pub(super) fn on_connection_closed_in_workspace(&mut self, old_conn_id: ConnectionId) {
        let fallback_cid = self.active_connection_id;
        let fallback_sid = self.active_connection().active_session_id.clone();
        for group in self.workspace.panes.values_mut() {
            for tab in &mut group.tabs {
                if let WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    subagent_id,
                } = tab
                    && *connection_id == old_conn_id
                {
                    *connection_id = fallback_cid;
                    *session_id = fallback_sid.clone();
                    *subagent_id = None;
                }
            }
        }
    }

    /// Updates tabs referencing a closed or deleted session on `conn_id`.
    pub(super) fn on_session_removed_in_workspace(
        &mut self,
        conn_id: ConnectionId,
        removed_sid: &str,
    ) {
        let fallback_sid = self
            .connections
            .iter()
            .find(|c| c.id == conn_id)
            .and_then(|c| c.active_session_id.clone());
        for group in self.workspace.panes.values_mut() {
            for tab in &mut group.tabs {
                if let WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    subagent_id,
                } = tab
                    && *connection_id == conn_id
                    && session_id.as_deref() == Some(removed_sid)
                {
                    *session_id = fallback_sid.clone();
                    *subagent_id = None;
                }
            }
        }
    }

    /// Updates tabs on `conn_id` with sessions that were closed without a word from the agent,
    /// because the connection is used for another one now.
    pub(super) fn release_closed_session_tabs(&mut self, conn_id: ConnectionId) {
        let Some(conn) = self.connections.iter().find(|c| c.id == conn_id) else {
            return;
        };
        let tabs = self.workspace.panes.values().flat_map(|g| &g.tabs);
        let closed: HashSet<String> = tabs
            .filter_map(|tab| match tab {
                WorkspaceTab::Session {
                    connection_id,
                    session_id: Some(sid),
                    ..
                } if *connection_id == conn_id => Some(sid),
                _ => None,
            })
            .filter(|sid| !conn.open_sessions.contains_key(*sid))
            .cloned()
            .collect();
        for sid in closed {
            self.on_session_removed_in_workspace(conn_id, &sid);
        }
    }

    /// Binds one unbound (`session_id: None`) tab on `conn_id` (preferring the focused pane) to
    /// `sid`. Returns `true` if a waiting tab was bound.
    pub(super) fn bind_first_unbound_tab_on(&mut self, conn_id: ConnectionId, sid: &str) -> bool {
        let focused = self.workspace.focused_pane;
        let mut order: Vec<PaneId> = Vec::with_capacity(self.workspace.panes.len());
        if self.workspace.panes.contains_key(&focused) {
            order.push(focused);
        }
        for &pid in self.workspace.layout.panes() {
            if pid != focused {
                order.push(pid);
            }
        }
        for pid in order {
            if let Some(group) = self.workspace.panes.get_mut(&pid) {
                // Check active tab first, then remaining tabs in the pane.
                if let Some(WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    ..
                }) = group.tabs.get_mut(group.active)
                    && *connection_id == conn_id
                    && session_id.is_none()
                {
                    *session_id = Some(sid.to_string());
                    return true;
                }
                for tab in &mut group.tabs {
                    if let WorkspaceTab::Session {
                        connection_id,
                        session_id,
                        ..
                    } = tab
                        && *connection_id == conn_id
                        && session_id.is_none()
                    {
                        *session_id = Some(sid.to_string());
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Binds unbound (`session_id: None`) tabs on `conn_id` once a session connects/starts.
    pub(super) fn bind_unbound_tabs_on(&mut self, conn_id: ConnectionId, sid: &str) {
        for group in self.workspace.panes.values_mut() {
            for tab in &mut group.tabs {
                if let WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    ..
                } = tab
                    && *connection_id == conn_id
                    && session_id.is_none()
                {
                    *session_id = Some(sid.to_string());
                }
            }
        }
    }

    /// Returns whether any pane currently displays `(conn_id, sid)` as its active tab.
    pub fn is_session_visible_in_any_pane(&self, conn_id: ConnectionId, sid: &str) -> bool {
        self.workspace.panes.values().any(|group| {
            matches!(
                group.active_tab(),
                Some(WorkspaceTab::Session {
                    connection_id,
                    session_id,
                    ..
                }) if *connection_id == conn_id && session_id.as_deref() == Some(sid)
            )
        })
    }

    /// Human-readable title for a tab in a pane's `TabStrip`.
    pub fn tab_title(&self, tab: &WorkspaceTab) -> String {
        match tab {
            WorkspaceTab::Session {
                connection_id,
                session_id,
                subagent_id,
            } => {
                let conn = self
                    .connections
                    .iter()
                    .find(|c| c.id == *connection_id)
                    .unwrap_or_else(|| self.active_connection());
                let sess = session_id
                    .as_deref()
                    .and_then(|sid| conn.open_sessions.get(sid))
                    .unwrap_or_else(|| conn.active_session());
                if let Some(sub_id) = subagent_id.as_deref() {
                    if let Some(sub) = sess.thread.find_thread(sub_id) {
                        return sub.subagent_display_title();
                    }
                    return sub_id.to_string();
                }
                if let Some(title) = sess.thread.title().filter(|t| !t.trim().is_empty()) {
                    return title.to_string();
                }
                if let Some(sid) = session_id.as_deref() {
                    if let Some(summary) = conn.session_list.find(sid)
                        && let Some(title) =
                            summary.title.as_deref().filter(|t| !t.trim().is_empty())
                    {
                        return title.to_string();
                    }
                    return sid.to_string();
                }
                conn.display_name()
            }
            WorkspaceTab::File { path } => path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| path.display().to_string()),
            WorkspaceTab::Media { title, .. } | WorkspaceTab::Diff { title, .. } => title.clone(),
        }
    }

    // -------------------------------------------------------------------------
    // Workspace layout persistence
    // -------------------------------------------------------------------------

    /// Captures the current split tree, ratios, and persistable tabs into a UI-agnostic
    /// [`SavedWorkspaceLayout`]. Returns `None` when the workspace is in the default
    /// single-pane, single-default-session zero-chrome state.
    pub fn snapshot_workspace_layout(&self) -> Option<SavedWorkspaceLayout> {
        const MAX_SAVED_DIFF_BYTES: usize = 256 * 1024;

        let root = self.workspace.layout.root()?;
        let mut saved_panes = Vec::new();
        let mut kept_ids = HashSet::new();

        for &pane_id in self.workspace.layout.panes() {
            let Some(group) = self.workspace.panes.get(&pane_id) else {
                continue;
            };
            let mut tabs = Vec::new();
            let mut active = 0usize;
            for (ix, tab) in group.tabs.iter().enumerate() {
                let saved = match tab {
                    WorkspaceTab::Session {
                        connection_id,
                        session_id,
                        ..
                    } => {
                        let conn = self.connections.iter().find(|c| c.id == *connection_id);
                        let summary = conn
                            .zip(session_id.as_deref())
                            .and_then(|(c, sid)| c.session_list.find(sid));
                        let open = conn
                            .zip(session_id.as_deref())
                            .and_then(|(c, sid)| c.open_sessions.get(sid));
                        // The agent opens a session at every start and forgets it if unused.
                        let unused = summary.is_none() && open.is_some_and(|s| s.is_unused());
                        Some(SavedWorkspaceTab::Session {
                            profile_id: conn.and_then(|c| c.active_profile_id.clone()),
                            session_id: session_id.clone().filter(|_| !unused),
                            cwd: open
                                .and_then(|s| s.thread.cwd())
                                .or(summary.map(|s| s.cwd.as_path()))
                                .filter(|_| !unused)
                                .map(Path::to_path_buf),
                        })
                    }
                    WorkspaceTab::File { path } => {
                        Some(SavedWorkspaceTab::File { path: path.clone() })
                    }
                    WorkspaceTab::Diff { title, patch, .. }
                        if patch.len() <= MAX_SAVED_DIFF_BYTES =>
                    {
                        Some(SavedWorkspaceTab::Diff {
                            title: title.clone(),
                            patch: patch.clone(),
                        })
                    }
                    WorkspaceTab::Diff { .. } | WorkspaceTab::Media { .. } => None,
                };
                if let Some(saved_tab) = saved {
                    if ix == group.active {
                        active = tabs.len();
                    }
                    tabs.push(saved_tab);
                }
            }
            if !tabs.is_empty() {
                active = active.min(tabs.len().saturating_sub(1));
                kept_ids.insert(pane_id);
                saved_panes.push(SavedPaneGroup {
                    pane_id,
                    tabs,
                    active,
                });
            }
        }

        let saved_root = dock_node_to_saved(root, &kept_ids)?;
        if saved_panes.len() == 1
            && saved_panes[0].tabs.len() == 1
            && matches!(
                saved_panes[0].tabs[0],
                SavedWorkspaceTab::Session {
                    session_id: None,
                    ..
                }
            )
        {
            return None;
        }

        let focused_pane = if kept_ids.contains(&self.workspace.focused_pane) {
            self.workspace.focused_pane
        } else {
            saved_panes[0].pane_id
        };
        let maximized_pane = self
            .workspace
            .layout
            .maximized()
            .copied()
            .filter(|id| saved_panes.len() > 1 && kept_ids.contains(id));

        Some(SavedWorkspaceLayout {
            root: saved_root,
            panes: saved_panes,
            focused_pane,
            maximized_pane,
        })
    }

    /// Updates `settings.workspace_layout` in memory without writing to disk. Returns `true`
    /// when the persisted snapshot changed.
    pub fn sync_workspace_layout_to_settings(&mut self) -> bool {
        if self.demo_mode {
            return false;
        }
        let next = self.snapshot_workspace_layout();
        let slot = &mut self.settings_store.settings_mut().workspace_layout;
        if *slot == next {
            return false;
        }
        *slot = next;
        true
    }

    /// Updates `settings.workspace_layout` and queues an asynchronous settings write if it changed.
    pub fn save_workspace_layout(&mut self) {
        if self.sync_workspace_layout_to_settings() {
            self.persist_settings();
        }
    }

    /// Restores a previously saved [`SavedWorkspaceLayout`] from `settings.json`, resolving
    /// profile IDs to live connections, skipping files that no longer exist on disk, and
    /// preloading previews for restored file tabs.
    pub fn restore_saved_workspace_layout(&mut self) {
        let Some(saved) = self.settings_store.settings().workspace_layout.clone() else {
            return;
        };
        let default_diff_mode = self.active_session().diff_mode;
        let fallback_conn_id = self.active_connection_id;

        let mut next_tab_id: u64 = 1;
        let mut restored_panes: HashMap<PaneId, PaneGroup> = HashMap::new();
        let mut files_to_load: Vec<PathBuf> = Vec::new();
        let mut sessions_to_load: Vec<(ConnectionId, String, Option<PathBuf>)> = Vec::new();
        let mut max_pane_id: PaneId = INITIAL_PANE_ID;

        for saved_group in &saved.panes {
            let mut tabs = Vec::new();
            let mut tab_ids = Vec::new();
            let mut active = 0usize;
            for (ix, saved_tab) in saved_group.tabs.iter().enumerate() {
                let restored = match saved_tab {
                    SavedWorkspaceTab::Session {
                        profile_id,
                        session_id,
                        cwd,
                    } => {
                        let conn_id = profile_id
                            .as_deref()
                            .and_then(|pid| {
                                self.connections
                                    .iter()
                                    .find(|c| c.active_profile_id.as_deref() == Some(pid))
                                    .map(|c| c.id)
                            })
                            .unwrap_or(fallback_conn_id);
                        if let Some(sid) = session_id.as_deref().filter(|s| !s.is_empty()) {
                            sessions_to_load.push((conn_id, sid.to_string(), cwd.clone()));
                        }
                        Some(WorkspaceTab::session(conn_id, session_id.clone(), None))
                    }
                    SavedWorkspaceTab::File { path } => {
                        if path.is_file() {
                            files_to_load.push(path.clone());
                            Some(WorkspaceTab::file(path.clone()))
                        } else {
                            None
                        }
                    }
                    SavedWorkspaceTab::Diff { title, patch } => Some(WorkspaceTab::diff(
                        title.clone(),
                        patch.clone(),
                        default_diff_mode,
                    )),
                };
                if let Some(tab) = restored {
                    if ix == saved_group.active {
                        active = tabs.len();
                    }
                    tabs.push(tab);
                    tab_ids.push(next_tab_id);
                    next_tab_id += 1;
                }
            }
            if !tabs.is_empty() {
                let first_tab = tabs.remove(0);
                let first_id = tab_ids.remove(0);
                let mut group = PaneGroup::new(first_tab, first_id);
                for (tab, tid) in tabs.into_iter().zip(tab_ids) {
                    group.push_tab(tab, tid);
                }
                group.active = active.min(group.tabs.len().saturating_sub(1));
                max_pane_id = max_pane_id.max(saved_group.pane_id);
                restored_panes.insert(saved_group.pane_id, group);
            }
        }

        let mut seen_ids = HashSet::new();
        let Some(root) = saved_node_to_dock(&saved.root, &restored_panes, &mut seen_ids) else {
            return;
        };
        restored_panes.retain(|id, _| seen_ids.contains(id));
        if restored_panes.is_empty() {
            return;
        }

        let mut layout = DockLayout::from_root(Some(root));
        if let Some(max_id) = saved.maximized_pane
            && layout.pane_count() > 1
            && layout.contains(&max_id)
        {
            let _ = layout.maximize(max_id);
        }
        let focused_pane = if restored_panes.contains_key(&saved.focused_pane) {
            saved.focused_pane
        } else {
            layout
                .panes()
                .first()
                .copied()
                .copied()
                .unwrap_or(INITIAL_PANE_ID)
        };

        self.workspace.layout = layout;
        self.workspace.panes = restored_panes;
        self.workspace.focused_pane = focused_pane;
        self.workspace.next_pane_id = max_pane_id.saturating_add(1);
        self.workspace.next_tab_id = next_tab_id.max(2);

        for (conn_id, sid, cwd) in sessions_to_load {
            self.ensure_session_loaded(conn_id, &sid);
            if let Some(conn) = self.connection_mut(conn_id)
                && let Some(session) = conn.open_sessions.get_mut(&sid)
                && session.thread.cwd().is_none()
            {
                session.thread.set_cwd(cwd);
            }
        }
        for path in files_to_load {
            self.ensure_file_preview_loaded(&path, false);
        }
        self.sync_active_from_focused_pane();
    }
}

fn dock_node_to_saved(
    node: &DockNode<PaneId>,
    kept_ids: &HashSet<PaneId>,
) -> Option<SavedDockNode> {
    match node {
        DockNode::Leaf(id) => kept_ids
            .contains(id)
            .then_some(SavedDockNode::Leaf { pane_id: *id }),
        DockNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let a = dock_node_to_saved(first, kept_ids);
            let b = dock_node_to_saved(second, kept_ids);
            match (a, b) {
                (Some(first), Some(second)) => Some(SavedDockNode::Split {
                    axis: match axis {
                        DockAxis::Horizontal => SavedDockAxis::Horizontal,
                        DockAxis::Vertical => SavedDockAxis::Vertical,
                    },
                    ratio_bps: SavedDockNode::ratio_to_bps(*ratio),
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
    }
}

fn saved_node_to_dock(
    node: &SavedDockNode,
    panes: &HashMap<PaneId, PaneGroup>,
    seen: &mut HashSet<PaneId>,
) -> Option<DockNode<PaneId>> {
    match node {
        SavedDockNode::Leaf { pane_id } => {
            if panes.contains_key(pane_id) && seen.insert(*pane_id) {
                Some(DockNode::Leaf(*pane_id))
            } else {
                None
            }
        }
        SavedDockNode::Split {
            axis,
            ratio_bps,
            first,
            second,
        } => {
            let a = saved_node_to_dock(first, panes, seen);
            let b = saved_node_to_dock(second, panes, seen);
            match (a, b) {
                (Some(first), Some(second)) => Some(DockNode::Split {
                    axis: match axis {
                        SavedDockAxis::Horizontal => DockAxis::Horizontal,
                        SavedDockAxis::Vertical => DockAxis::Vertical,
                    },
                    ratio: SavedDockNode::bps_to_ratio(*ratio_bps),
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, SessionActivity};
    use rune::TextEdit;

    use super::*;
    use crate::{demo, worker::WorkerRuntime};

    fn shown(s: &AppState, path: &Path) -> Option<String> {
        s.file_previews.get(path)?.content.clone()
    }

    #[test]
    fn suggested_files_are_from_the_folder_of_the_session() {
        let root = std::env::temp_dir().join(format!("agentpool-folders-{}", std::process::id()));
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        s.runtime = Some(WorkerRuntime::start(s.inbox_tx.clone(), Arc::new(|| {})));
        let (tx, _requests) = async_channel::unbounded();
        s.active_connection_mut().request_tx = tx;
        for id in ["one", "two"] {
            std::fs::create_dir_all(root.join(id)).unwrap();
            std::fs::write(root.join(id).join(format!("notes-{id}.md")), id).unwrap();
            let created = AgentEvent::SessionCreated {
                session_id: id.into(),
                cwd: Some(root.join(id)),
                config_options: vec![],
                available_commands: vec![],
                delegation_id: None,
            };
            s.handle_agent_events_for(1, vec![created]);
        }
        // Side by side, going back and forth.
        s.resume_or_switch_session("one");
        let first = s.workspace.focused_pane;
        let second = s.open_session_in_split(1, "two".into());
        for (pane, id) in [(first, "one"), (second, "two"), (first, "one")] {
            s.focus_pane(pane);
            let folder = s.active_connection().workspace_files_cwd.clone();
            assert_eq!(folder, Some(root.join(id)), "read now");
            let target = s.focused_pane_target();
            target.session_mut(&mut s).composer = TextEdit::new("see @notes");
            assert_eq!(
                s.at_file_matches_for(&target),
                None,
                "not from the other one"
            );
            let (at, files) = loop {
                let loaded = s.inbox_rx.recv_blocking().unwrap();
                s.inbox_tx.try_send(loaded).unwrap();
                AppState::poll(&mut s, 0.0, &mut Tx::default());
                if let Some(found) = s.at_file_matches_for(&target) {
                    break found;
                }
            };
            assert_eq!(files, [format!("notes-{id}.md")]);
            s.select_at_file_for(&target, at, files[0].clone());
            let session = target.session_mut(&mut s);
            let attached = session.attached_files.pop().unwrap();
            assert_eq!(std::fs::read_to_string(attached).unwrap(), id);
            session.at_dismissed = false;
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_open_file_shows_what_the_agent_has_changed() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let path =
            std::env::temp_dir().join(format!("agentpool-viewer-test-{}.txt", std::process::id()));
        let write = |text: &str| std::fs::write(&path, text).unwrap();

        write("version 1");
        s.open_file_in_tab(path.clone(), true);
        assert_eq!(shown(&s, &path).as_deref(), Some("version 1"));
        write("version 2");
        s.open_file_in_tab(path.clone(), true);
        assert_eq!(shown(&s, &path).as_deref(), Some("version 2"));

        write("version 3");
        for activity in [
            SessionActivity::Running,
            SessionActivity::Idle { stop_reason: None },
        ] {
            let event = Box::new(AgentEvent::SessionState(activity));
            let session_id = "sess-arch".into();
            s.handle_agent_events_for(1, vec![AgentEvent::SessionEvent { session_id, event }]);
        }
        assert_eq!(shown(&s, &path).as_deref(), Some("version 3"));

        // With the background worker the old content stays until the new one is there.
        write("version 4");
        s.runtime = Some(WorkerRuntime::start(s.inbox_tx.clone(), Arc::new(|| {})));
        s.reload_file_preview(path.clone());
        assert_eq!(shown(&s, &path).as_deref(), Some("version 3"));
        let loaded = s.inbox_rx.recv_blocking().unwrap();
        s.inbox_tx.try_send(loaded).unwrap();
        AppState::poll(&mut s, 0.0, &mut Tx::default());
        assert_eq!(shown(&s, &path).as_deref(), Some("version 4"));
        std::fs::remove_file(&path).unwrap();
    }
}
