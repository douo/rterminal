use std::sync::Arc;

use gpui::{
    ClipboardItem, Context, FocusHandle, FontFallbacks, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Render, ScrollDelta, ScrollWheelEvent, Window, canvas,
    div, fill, point, prelude::*, px,
};
use parking_lot::Mutex;

use crate::cli::Theme;
use crate::grid_cells::{
    RowSnapshot, SelectionPoint, extract_selection_text, normalize_selection_col,
};
use crate::keyboard::{is_copy_shortcut, is_select_all_shortcut};
use crate::render::{
    RowRenderCache, TEXT_PADDING_X, TEXT_PADDING_Y, line_height_for, measure_cell_width,
    palette_for,
};
use crate::terminal::SelectionState;

#[derive(Clone)]
pub(crate) struct SnapshotTabData {
    pub(crate) title: String,
    pub(crate) lines: Arc<Vec<Arc<RowSnapshot>>>,
    pub(crate) cols: usize,
    pub(crate) font_family: String,
    pub(crate) font_fallbacks: Option<FontFallbacks>,
    pub(crate) font_size: Pixels,
    pub(crate) theme: Theme,
}

pub(crate) struct SnapshotTab {
    pub(crate) focus_handle: FocusHandle,
    data: SnapshotTabData,
    top_line: usize,
    cell_width: Pixels,
    selection: SelectionState,
    row_render_cache: Arc<Mutex<RowRenderCache>>,
}

impl SnapshotTab {
    pub(crate) fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        mut data: SnapshotTabData,
    ) -> Self {
        data.cols = data.cols.max(1);
        let line_height = line_height_for(data.font_size);
        let visible_rows = visible_rows_for_height(window.viewport_size().height, line_height);
        let top_line = data.lines.len().saturating_sub(visible_rows);
        let cell_width = measure_cell_width(
            window,
            &data.font_family,
            data.font_fallbacks.as_ref(),
            data.font_size,
        )
        .max(px(1.0));
        Self {
            focus_handle: cx.focus_handle(),
            data,
            top_line,
            cell_width,
            selection: SelectionState::default(),
            row_render_cache: Arc::new(Mutex::new(RowRenderCache::default())),
        }
    }

    pub(crate) fn title(&self) -> String {
        self.data.title.clone()
    }

    fn line_height(&self) -> Pixels {
        line_height_for(self.data.font_size)
    }

    fn normalize_point(&self, row: usize, col: usize) -> SelectionPoint {
        let safe_row = row.min(self.data.lines.len().saturating_sub(1));
        let safe_col = self
            .data
            .lines
            .get(safe_row)
            .map(|cells| normalize_selection_col(cells, col.min(self.data.cols - 1)))
            .unwrap_or(0);
        SelectionPoint {
            row: safe_row,
            col: safe_col,
        }
    }

    fn mouse_grid_point(
        &self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
    ) -> SelectionPoint {
        let line_height = self.line_height().max(px(1.0));
        let visible = visible_rows_for_height(window.viewport_size().height, line_height);
        let raw_col = ((position.x - TEXT_PADDING_X) / self.cell_width.max(px(1.0))).floor() as i32;
        let raw_row = ((position.y - TEXT_PADDING_Y) / line_height).floor() as i32;
        let visible_row = raw_row.clamp(0, (visible as i32).max(1) - 1) as usize;
        let col = raw_col.clamp(0, self.data.cols as i32 - 1) as usize;
        let row = self
            .top_line
            .saturating_add(visible_row)
            .min(self.data.lines.len().saturating_sub(1));
        self.normalize_point(row, col)
    }

    fn copy_range_to_clipboard(
        &self,
        start: SelectionPoint,
        end: SelectionPoint,
        cx: &mut Context<Self>,
    ) -> bool {
        let text = extract_selection_text(&self.data.lines, start, end);
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    fn all_range(&self) -> Option<(SelectionPoint, SelectionPoint)> {
        let last_row = self.data.lines.len().checked_sub(1)?;
        Some((
            SelectionPoint { row: 0, col: 0 },
            self.normalize_point(last_row, self.data.cols - 1),
        ))
    }

    pub(crate) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_copy_shortcut(&event.keystroke) {
            let copied = self
                .selection
                .bounds()
                .is_some_and(|(s, e)| self.copy_range_to_clipboard(s, e, cx));
            if !copied && let Some((s, e)) = self.all_range() {
                self.copy_range_to_clipboard(s, e, cx);
            }
        } else if is_select_all_shortcut(&event.keystroke)
            && let Some((start, end)) = self.all_range()
        {
            self.selection.start(start, MouseButton::Left);
            self.selection.update_focus(end);
            self.selection.finish_drag();
        } else if event.keystroke.key.eq_ignore_ascii_case("escape")
            && self.selection.bounds().is_some()
        {
            self.selection.clear();
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || self.data.lines.is_empty() {
            return;
        }
        self.selection.start(
            self.mouse_grid_point(event.position, window),
            MouseButton::Left,
        );
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) || !self.selection.is_dragging() {
            return;
        }
        if self
            .selection
            .update_focus(self.mouse_grid_point(event.position, window))
        {
            cx.notify();
        }
        cx.stop_propagation();
    }

    pub(crate) fn on_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || !self.selection.is_dragging() {
            return;
        }
        self.selection
            .update_focus(self.mouse_grid_point(event.position, window));
        self.selection.finish_drag();
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_height = self.line_height().max(px(1.0));
        let y_steps = match event.delta {
            ScrollDelta::Pixels(pixels) => (pixels.y / line_height).round() as i32,
            ScrollDelta::Lines(lines) => lines.y.round() as i32,
        };
        if y_steps == 0 {
            return;
        }
        let visible = visible_rows_for_height(window.viewport_size().height, line_height);
        let max_top = self.data.lines.len().saturating_sub(visible) as i32;
        let next = (self.top_line as i32 + y_steps).clamp(0, max_top) as usize;
        if next != self.top_line {
            self.top_line = next;
            cx.notify();
        }
        cx.stop_propagation();
    }
}

impl Render for SnapshotTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let data = self.data.clone();
        let top_line = self.top_line;
        let line_height = self.line_height();
        let cell_width = self.cell_width;
        let palette = palette_for(self.data.theme);
        let selection = self.selection.bounds();
        let row_render_cache = Arc::clone(&self.row_render_cache);

        div()
            .id("snapshot-tab")
            .size_full()
            .bg(palette.app_bg)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .child(
                canvas(
                    move |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.paint_quad(fill(bounds, palette.terminal_bg));
                        let origin = bounds.origin + point(TEXT_PADDING_X, TEXT_PADDING_Y);
                        let visible_rows = visible_rows_for_height(bounds.size.height, line_height);
                        let start_line =
                            top_line.min(data.lines.len().saturating_sub(visible_rows));

                        let mut cache = row_render_cache.lock();
                        cache.prepare_frame(
                            &data.font_family,
                            data.font_fallbacks.as_ref(),
                            data.font_size,
                            cell_width,
                            None,
                        );
                        for (row_offset, row) in data
                            .lines
                            .iter()
                            .skip(start_line)
                            .take(visible_rows)
                            .enumerate()
                        {
                            cache.paint_row(
                                row,
                                start_line + row_offset,
                                origin.x,
                                origin.y + row_offset as f32 * line_height,
                                line_height,
                                selection,
                                palette.selection_bg,
                                window,
                                cx,
                            );
                        }
                    },
                )
                .size_full(),
            )
    }
}

fn visible_rows_for_height(height: Pixels, line_height: Pixels) -> usize {
    let line_height = line_height.max(px(1.0));
    let usable = (height - (TEXT_PADDING_Y * 2.0)).max(line_height);
    ((usable / line_height).floor() as usize).max(1)
}
