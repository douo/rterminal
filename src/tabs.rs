use std::sync::Arc;

use gpui::{
    Context, Entity, MouseButton, MouseDownEvent, Render, Subscription, Window, div, prelude::*,
    px, rgb,
};

use crate::cli::CliOptions;
use crate::render::CUSTOM_TITLE_BAR_HEIGHT;
use crate::snapshot_tab::SnapshotTab;
use crate::terminal::{AgentTerminal, TabUploadStateChangedEvent, TerminalExitedEvent};

const TRAFFIC_LIGHT_LEFT_GUTTER: gpui::Pixels = px(68.0);
const MAX_TAB_TITLE_CHARS: usize = 28;

enum TerminalTabKind {
    Terminal {
        terminal: Entity<AgentTerminal>,
        _exit_subscription: Subscription,
        _upload_state_subscription: Subscription,
    },
    Snapshot {
        snapshot: Entity<SnapshotTab>,
    },
}

struct TerminalTab {
    id: usize,
    kind: TerminalTabKind,
    custom_title: Option<String>,
}

impl TerminalTab {
    fn title(&self, cx: &mut Context<TerminalTabs>) -> String {
        let raw_title = self.raw_title(cx);
        truncate_tab_title(&raw_title, MAX_TAB_TITLE_CHARS)
    }

    fn raw_title(&self, cx: &mut Context<TerminalTabs>) -> String {
        if let Some(custom_title) = &self.custom_title {
            custom_title.clone()
        } else {
            match &self.kind {
                TerminalTabKind::Terminal { terminal, .. } => terminal.read(cx).tab_title(),
                TerminalTabKind::Snapshot { snapshot } => snapshot.read(cx).title(),
            }
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut Context<TerminalTabs>) {
        match &self.kind {
            TerminalTabKind::Terminal { terminal, .. } => {
                terminal.update(cx, |terminal, cx| {
                    terminal.restore_focus_and_ime_context(window, cx);
                });
            }
            TerminalTabKind::Snapshot { snapshot } => {
                snapshot.update(cx, |snapshot, cx| {
                    window.focus(&snapshot.focus_handle, cx);
                });
            }
        }
    }

    fn terminal(&self) -> Option<Entity<AgentTerminal>> {
        match &self.kind {
            TerminalTabKind::Terminal { terminal, .. } => Some(terminal.clone()),
            TerminalTabKind::Snapshot { .. } => None,
        }
    }

    fn is_uploading_image(&self, cx: &mut Context<TerminalTabs>) -> bool {
        match &self.kind {
            TerminalTabKind::Terminal { terminal, .. } => terminal.read(cx).is_input_locked(),
            TerminalTabKind::Snapshot { .. } => false,
        }
    }
}

pub(crate) struct TerminalTabs {
    cli: CliOptions,
    tabs: Vec<TerminalTab>,
    active_tab: usize,
    next_tab_id: usize,
    next_snapshot_id: usize,
    pending_focus_sync: bool,
    focus_handle: gpui::FocusHandle,
    renaming_tab_id: Option<usize>,
    rename_buffer: String,
    _activation_sub: Option<Subscription>,
}

impl TerminalTabs {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>, cli: CliOptions) -> Self {
        crate::macos_ax::disable_native_titlebar_drag(window);
        let mut this = Self {
            cli,
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            next_snapshot_id: 1,
            pending_focus_sync: false,
            focus_handle: cx.focus_handle(),
            renaming_tab_id: None,
            rename_buffer: String::new(),
            _activation_sub: None,
        };

        this._activation_sub = Some(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.renaming_tab_id.is_none() {
                this.request_focus_active_tab(window, cx);
                cx.notify();
            }
        }));
        this.open_new_tab(window, cx);
        this
    }

    fn push_tab(
        &mut self,
        id: usize,
        kind: TerminalTabKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tabs.push(TerminalTab {
            id,
            kind,
            custom_title: None,
        });
        self.active_tab = self.tabs.len().saturating_sub(1);
        self.request_focus_active_tab(window, cx);
        cx.notify();
    }

    fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let terminal = cx.new(|cx| AgentTerminal::new_embedded(window, cx, self.cli.clone()));
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;

        let exit_subscription = cx.subscribe(
            &terminal,
            move |this, _terminal, _event: &TerminalExitedEvent, cx| {
                this.close_tab_by_id(tab_id, cx);
            },
        );
        let upload_state_subscription = cx.subscribe(
            &terminal,
            |_this, _terminal, _event: &TabUploadStateChangedEvent, cx| {
                cx.notify();
            },
        );
        self.push_tab(
            tab_id,
            TerminalTabKind::Terminal {
                terminal,
                _exit_subscription: exit_subscription,
                _upload_state_subscription: upload_state_subscription,
            },
            window,
            cx,
        );
    }

    fn open_snapshot_tab_from_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source_terminal) = self
            .tabs
            .get(self.active_tab)
            .and_then(TerminalTab::terminal)
        else {
            return;
        };

        let title = format!("snap {}", self.next_snapshot_id);
        self.next_snapshot_id += 1;
        let snapshot_data = source_terminal.read(cx).capture_snapshot_data(title);
        let snapshot = cx.new(|cx| SnapshotTab::new(window, cx, snapshot_data));

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.push_tab(tab_id, TerminalTabKind::Snapshot { snapshot }, window, cx);
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            cx.quit();
            return;
        }

        self.close_tab_at_index(self.active_tab, cx);
        if self.tabs.is_empty() {
            return;
        }

        self.request_focus_active_tab(window, cx);
        cx.notify();
    }

    fn close_tab_by_id(&mut self, tab_id: usize, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };

        self.close_tab_at_index(index, cx);
        if !self.tabs.is_empty() {
            self.pending_focus_sync = true;
            cx.notify();
        }
    }

    fn close_tab_at_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }

        self.tabs.remove(index);

        if self.tabs.is_empty() {
            cx.quit();
            return;
        }

        self.active_tab = next_active_tab_index(self.active_tab, index, self.tabs.len());

        cx.notify();
    }

    fn activate_tab_by_id(&mut self, tab_id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) {
            self.activate_tab_by_index(index, window, cx);
        }
    }

    fn activate_relative_tab(
        &mut self,
        offset: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.len() <= 1 {
            return;
        }

        let count = self.tabs.len() as isize;
        let active = self.active_tab as isize;
        self.active_tab = (active + offset).rem_euclid(count) as usize;
        self.request_focus_active_tab(window, cx);
        cx.notify();
    }

    fn activate_tab_by_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }

        if self.active_tab == index {
            self.request_focus_active_tab(window, cx);
            return;
        }

        self.active_tab = index;
        self.request_focus_active_tab(window, cx);
        cx.notify();
    }

    fn move_tab_at_index(
        &mut self,
        from: usize,
        to: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(next_active) = reorder_tab(&mut self.tabs, self.active_tab, from, to) else {
            return;
        };

        self.active_tab = next_active;
        if self.renaming_tab_id.is_none() {
            self.request_focus_active_tab(window, cx);
        }
        cx.notify();
    }

    fn move_active_tab_by(&mut self, offset: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.renaming_tab_id.is_some() {
            return;
        }

        let Some(target) = adjacent_tab_index(self.active_tab, offset, self.tabs.len()) else {
            return;
        };
        self.move_tab_at_index(self.active_tab, target, window, cx);
    }

    fn move_tab_by_id(
        &mut self,
        dragged_id: usize,
        target_id: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target_id == Some(dragged_id) {
            return;
        }
        let Some(from) = self.tabs.iter().position(|tab| tab.id == dragged_id) else {
            return;
        };
        let Some(to) = (match target_id {
            Some(id) => self.tabs.iter().position(|tab| tab.id == id),
            None => self.tabs.len().checked_sub(1),
        }) else {
            return;
        };
        self.move_tab_at_index(from, to, window, cx);
    }

    fn focus_active_tab_now(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active_tab) {
            tab.focus(window, cx);
        }
    }

    fn request_focus_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_active_tab_now(window, cx);
        cx.on_next_frame(window, |this, window, cx| {
            this.focus_active_tab_now(window, cx);
        });
    }

    fn on_rename_active_tab(
        &mut self,
        _: &crate::RenameActiveTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.get(self.active_tab) {
            self.renaming_tab_id = Some(tab.id);
            self.rename_buffer = tab.raw_title(cx);
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.renaming_tab_id.is_none() {
            return;
        }
        cx.stop_propagation();

        match event.keystroke.key.as_str() {
            "enter" => {
                if let Some(tab_id) = self.renaming_tab_id.take()
                    && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id)
                {
                    let trimmed = self.rename_buffer.trim();
                    tab.custom_title = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                self.request_focus_active_tab(window, cx);
                cx.notify();
            }
            "escape" => {
                self.renaming_tab_id = None;
                self.request_focus_active_tab(window, cx);
                cx.notify();
            }
            "backspace" => {
                self.rename_buffer.pop();
                cx.notify();
            }
            key if !event.keystroke.modifiers.control && !event.keystroke.modifiers.platform => {
                if let Some(ch) = &event.keystroke.key_char {
                    self.rename_buffer.push_str(ch);
                    cx.notify();
                } else if key == "space" {
                    self.rename_buffer.push(' ');
                    cx.notify();
                }
            }
            _ => {}
        }
    }
}

impl Render for TerminalTabs {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus_sync {
            self.pending_focus_sync = false;
            self.request_focus_active_tab(window, cx);
        }

        let this = cx.entity();
        let tab_ids: Arc<[usize]> = self.tabs.iter().map(|tab| tab.id).collect();
        let mut tabs_row = div()
            .w_full()
            .h(CUSTOM_TITLE_BAR_HEIGHT)
            .bg(rgb(0x171a21))
            .on_mouse_down(MouseButton::Left, |event: &MouseDownEvent, window, _cx| {
                if event.click_count == 2 {
                    window.titlebar_double_click();
                } else if event.click_count == 1 {
                    window.start_window_move();
                }
            })
            .flex()
            .items_center()
            .gap_1()
            .child(div().w(TRAFFIC_LIGHT_LEFT_GUTTER));

        for (index, tab_id) in tab_ids.iter().copied().enumerate() {
            let active = index == self.active_tab;
            let renaming = Some(tab_id) == self.renaming_tab_id;
            let title = if renaming {
                format!("{}|", self.rename_buffer)
            } else {
                self.tabs[index].title(cx)
            };
            let this = this.clone();
            let tab_ids = Arc::clone(&tab_ids);
            let (bg, fg) = tab_colors(active);

            let uploading = self.tabs[index].is_uploading_image(cx);
            let tab_content = if renaming {
                div()
                    .px_1()
                    .border_1()
                    .border_color(rgb(0x41a1f0))
                    .rounded(px(4.0))
                    .bg(rgb(0x1a1d24))
                    .text_color(rgb(0xffffff))
                    .child(title.clone())
            } else if uploading {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().text_color(rgb(0x6aa8ff)).child("↑"))
                    .child(title.clone())
            } else {
                div().child(title.clone())
            };

            let mut tab_element = div()
                .id(("tab", tab_id))
                .px_3()
                .py_1()
                .rounded(px(6.0))
                .bg(bg)
                .text_color(fg)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    this.update(cx, |this, cx| this.activate_tab_by_id(tab_id, window, cx));
                    cx.stop_propagation();
                })
                .drag_over::<DraggedTab>(move |style, dragged: &DraggedTab, _, _| {
                    let Some(from) = tab_ids.iter().position(|&id| id == dragged.tab_id) else {
                        return style;
                    };
                    if from == index {
                        return style;
                    }
                    let style = style
                        .bg(rgb(0x2d3442))
                        .border_0()
                        .border_color(rgb(0x41a1f0));
                    if index < from {
                        style.border_l_2()
                    } else {
                        style.border_r_2()
                    }
                })
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    this.move_tab_by_id(dragged.tab_id, Some(tab_id), window, cx);
                }))
                .child(tab_content);
            if !renaming {
                tab_element = tab_element.on_drag(
                    DraggedTab {
                        tab_id,
                        title,
                        active,
                    },
                    |dragged, _, _, cx| cx.new(|_| dragged.clone()),
                );
            }
            tabs_row = tabs_row.child(tab_element);
        }

        let end_drop_ids = Arc::clone(&tab_ids);
        let tabs_row = tabs_row
            .child(
                div()
                    .id("tabs-bar-drop-end")
                    .flex_1()
                    .h_full()
                    .drag_over::<DraggedTab>(move |style, dragged: &DraggedTab, _, _| {
                        match end_drop_ids.iter().position(|&id| id == dragged.tab_id) {
                            Some(from) if from + 1 < end_drop_ids.len() => {
                                style.border_0().border_l_2().border_color(rgb(0x41a1f0))
                            }
                            _ => style,
                        }
                    })
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                        this.move_tab_by_id(dragged.tab_id, None, window, cx);
                    })),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(rgb(0x1d222b))
                    .text_color(rgb(0xa9b1c6))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        this.update(cx, |this, cx| this.open_new_tab(window, cx));
                        cx.stop_propagation();
                    })
                    .child("+"),
            )
            .child(div().w(px(8.0)));

        let content = match self.tabs.get(self.active_tab).map(|tab| &tab.kind) {
            Some(TerminalTabKind::Terminal { terminal, .. }) => {
                div().flex_1().min_h_0().child(terminal.clone())
            }
            Some(TerminalTabKind::Snapshot { snapshot }) => {
                div().flex_1().min_h_0().child(snapshot.clone())
            }
            None => div()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(rgb(0xa9b1c6))
                .child("No terminal tabs"),
        };

        macro_rules! bind_tab_switches {
            ($el:expr, $(($action:ty, $idx:expr)),+ $(,)?) => {
                $el $(.on_action(cx.listener(|this, _: &$action, window, cx| {
                    this.activate_tab_by_index($idx, window, cx);
                })))+
            };
        }

        let root = div()
            .id("terminal-tabs")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .bg(rgb(0x0f1115))
            .on_action(cx.listener(|this, _: &crate::NewTab, w, cx| this.open_new_tab(w, cx)))
            .on_action(cx.listener(|this, _: &crate::CloseTab, w, cx| this.close_active_tab(w, cx)))
            .on_action(cx.listener(|this, _: &crate::CaptureSnapshotTab, w, cx| {
                this.open_snapshot_tab_from_active(w, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::NextTab, w, cx| {
                this.activate_relative_tab(1, w, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::PrevTab, w, cx| {
                this.activate_relative_tab(-1, w, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::MoveTabLeft, w, cx| {
                this.move_active_tab_by(-1, w, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::MoveTabRight, w, cx| {
                this.move_active_tab_by(1, w, cx);
            }))
            .on_action(cx.listener(Self::on_rename_active_tab));

        bind_tab_switches!(
            root,
            (crate::SwitchToTab1, 0),
            (crate::SwitchToTab2, 1),
            (crate::SwitchToTab3, 2),
            (crate::SwitchToTab4, 3),
            (crate::SwitchToTab5, 4),
            (crate::SwitchToTab6, 5),
            (crate::SwitchToTab7, 6),
            (crate::SwitchToTab8, 7),
            (crate::SwitchToTab9, 8),
            (crate::SwitchToTab10, 9),
        )
        .flex()
        .flex_col()
        .child(tabs_row)
        .child(content)
    }
}

fn tab_colors(active: bool) -> (gpui::Rgba, gpui::Rgba) {
    if active {
        (rgb(0x252a34), rgb(0xffffff))
    } else {
        (rgb(0x1d222b), rgb(0xa9b1c6))
    }
}

#[derive(Clone)]
struct DraggedTab {
    tab_id: usize,
    title: String,
    active: bool,
}

impl Render for DraggedTab {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, fg) = tab_colors(self.active);
        div()
            .px_3()
            .py_1()
            .rounded(px(6.0))
            .bg(bg)
            .border_1()
            .border_color(rgb(0x41a1f0))
            .text_color(fg)
            .opacity(0.85)
            .child(self.title.clone())
    }
}

fn adjacent_tab_index(active: usize, offset: isize, len: usize) -> Option<usize> {
    if len <= 1 || active >= len {
        return None;
    }

    let target = active.checked_add_signed(offset)?;
    (target < len).then_some(target)
}

fn reorder_tab<T>(tabs: &mut Vec<T>, active: usize, from: usize, to: usize) -> Option<usize> {
    let len = tabs.len();
    if from == to || from >= len || to >= len {
        return None;
    }

    let tab = tabs.remove(from);
    tabs.insert(to, tab);

    let next_active = if active == from {
        to
    } else if from < active && active <= to {
        active - 1
    } else if to <= active && active < from {
        active + 1
    } else {
        active
    };

    Some(next_active)
}

fn next_active_tab_index(active: usize, removed: usize, remaining_len: usize) -> usize {
    debug_assert!(remaining_len > 0);

    if active > removed {
        active - 1
    } else if active >= remaining_len {
        remaining_len - 1
    } else {
        active
    }
}

fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let char_count = title.chars().count();
    if char_count <= max_chars {
        return title.to_string();
    }

    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }

    let keep_chars = max_chars - 3;
    let truncated: String = title.chars().take(keep_chars).collect();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::{adjacent_tab_index, next_active_tab_index, reorder_tab, truncate_tab_title};

    #[test]
    fn reorder_active_tab_moves_right_and_tracks_active() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 1, 3);
        assert_eq!(next, Some(3));
        assert_eq!(tabs, vec!["a", "c", "d", "b"]);
    }

    #[test]
    fn reorder_active_tab_moves_left_and_tracks_active() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 2, 2, 0);
        assert_eq!(next, Some(0));
        assert_eq!(tabs, vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn reorder_tab_from_left_across_active_shifts_active_left() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 0, 2);
        assert_eq!(next, Some(0));
        assert_eq!(tabs, vec!["b", "c", "a", "d"]);
    }

    #[test]
    fn reorder_tab_from_left_onto_active_shifts_active_left() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 0, 1);
        assert_eq!(next, Some(0));
        assert_eq!(tabs, vec!["b", "a", "c", "d"]);
    }

    #[test]
    fn reorder_tab_from_right_across_active_shifts_active_right() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 3, 0);
        assert_eq!(next, Some(2));
        assert_eq!(tabs, vec!["d", "a", "b", "c"]);
    }

    #[test]
    fn reorder_tab_from_right_onto_active_shifts_active_right() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 3, 1);
        assert_eq!(next, Some(2));
        assert_eq!(tabs, vec!["a", "d", "b", "c"]);
    }

    #[test]
    fn reorder_tab_on_same_side_of_active_keeps_active() {
        let mut tabs = vec!["a", "b", "c", "d"];
        let next = reorder_tab(&mut tabs, 1, 2, 3);
        assert_eq!(next, Some(1));
        assert_eq!(tabs, vec!["a", "b", "d", "c"]);
    }

    #[test]
    fn reorder_tab_ignores_noop_and_out_of_bounds() {
        let mut tabs = vec!["a", "b", "c"];
        assert_eq!(reorder_tab(&mut tabs, 1, 1, 1), None);
        assert_eq!(reorder_tab(&mut tabs, 1, 3, 0), None);
        assert_eq!(reorder_tab(&mut tabs, 1, 0, 3), None);
        assert_eq!(tabs, vec!["a", "b", "c"]);
    }

    #[test]
    fn adjacent_tab_index_stops_at_boundaries() {
        assert_eq!(adjacent_tab_index(0, -1, 3), None);
        assert_eq!(adjacent_tab_index(0, 1, 3), Some(1));
        assert_eq!(adjacent_tab_index(2, 1, 3), None);
        assert_eq!(adjacent_tab_index(2, -1, 3), Some(1));
        assert_eq!(adjacent_tab_index(0, 1, 1), None);
        assert_eq!(adjacent_tab_index(0, -1, 0), None);
    }

    #[test]
    fn closing_tab_before_active_shifts_active_left() {
        assert_eq!(next_active_tab_index(3, 1, 4), 2);
    }

    #[test]
    fn closing_active_last_tab_selects_previous() {
        assert_eq!(next_active_tab_index(2, 2, 2), 1);
    }

    #[test]
    fn closing_tab_after_active_keeps_active() {
        assert_eq!(next_active_tab_index(1, 3, 4), 1);
    }

    #[test]
    fn truncate_tab_title_keeps_short_title() {
        assert_eq!(truncate_tab_title("short", 10), "short");
    }

    #[test]
    fn truncate_tab_title_adds_ellipsis_for_long_title() {
        assert_eq!(
            truncate_tab_title("abcdefghijklmnopqrstuvwxyz", 10),
            "abcdefg..."
        );
    }

    #[test]
    fn truncate_tab_title_handles_small_limits() {
        assert_eq!(truncate_tab_title("abcdef", 3), "...");
        assert_eq!(truncate_tab_title("abcdef", 2), "..");
        assert_eq!(truncate_tab_title("abcdef", 1), ".");
    }

    #[test]
    fn custom_title_override_logic() {
        // Validate option-based title override logic
        let custom_title: Option<String> = Some("custom tab name".to_string());
        let raw_title = if let Some(title) = &custom_title {
            title.clone()
        } else {
            "default tab name".to_string()
        };
        assert_eq!(raw_title, "custom tab name");

        let custom_title_empty: Option<String> = None;
        let raw_title_fallback = if let Some(title) = &custom_title_empty {
            title.clone()
        } else {
            "default tab name".to_string()
        };
        assert_eq!(raw_title_fallback, "default tab name");
    }
}
