use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as AlacTermEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::sixel::{SixelImage, decode_sixel_payload, decode_tmux_passthrough_sixel};
use alacritty_terminal::term::{ClipboardType, Config, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, Processor, StdSyncHandler};
use anyhow::{Context as _, Result, ensure};
use gpui::{
    Bounds, ClipboardItem, Context, EventEmitter, FocusHandle, FontFallbacks, Pixels, Subscription,
    Task, Window, px,
};
use parking_lot::Mutex;
use portable_pty::{Child, MasterPty, PtySize};
use serde::Serialize;
use serde_json::json;

use crate::cli::{AmbiguousWidth, CliOptions, Theme};
use crate::color::{ColorLut, indexed_to_rgb};
use crate::convenience::{
    ConvenienceState,
    input_method::{self, InputModeChangeListener},
};
use crate::debug_server::{
    DebugHttpConfig, DebugInputSink, DebugTabHandle, SharedDebugState, env_flag_enabled,
    register_debug_http_tab,
};
use crate::font_fallback::font_fallback_families;
pub(crate) use crate::grid_cells::{CellSnapshot, RowSnapshot, ScreenSnapshot};
use crate::grid_cells::{
    SelectionPoint, blank_cell, cell_advance_cols, push_row_text_without_wide_spacers,
    row_text_without_wide_spacers, snapshot_cell_with_lut,
};
use crate::input::{ExternalFileDragState, FocusActivationMouseGuard};
use crate::input_log::InputLogger;
use crate::input_mirror::InputLineMirror;
use crate::keyboard::encode_keystroke;
use crate::pty::{PtySession, PtyWriteHandle};
use crate::remote_paste::{
    ImagePastePayload, SshTarget, UploadCancelToken, UploadError, UploadProgressEvent,
    detect_active_ssh_target, format_byte_size, format_paths_for_paste, upload_images_over_ssh,
};
use crate::render::{
    CUSTOM_TITLE_BAR_HEIGHT, RowRenderCache, STATUS_BAR_HEIGHT, TEXT_PADDING_X, TEXT_PADDING_Y,
    line_height_for, measure_cell_width,
};
use crate::sixel::{
    PtyPixelSize, SixelStreamActionRef, SixelStreamParser, TerminalImages, pty_pixel_size_for_grid,
};
use crate::snapshot_tab::SnapshotTabData;
use crate::text_utils::summarize_text_for_trace;

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const MIN_COLS: u16 = 2;
const MIN_ROWS: u16 = 1;
pub(crate) const DEFAULT_FONT_SIZE: Pixels = px(14.0);
pub(crate) const MIN_FONT_SIZE: Pixels = px(8.0);
pub(crate) const MAX_FONT_SIZE: Pixels = px(48.0);
const INPUT_TRACE_ENV: &str = "AGENT_TUI_INPUT_TRACE";
const MAX_PTY_BATCH_CHUNKS: usize = 256;
const MAX_PTY_BATCH_BYTES: usize = 256 * 1024;
const CURSOR_SLIDE_DURATION: Duration = Duration::from_millis(80);
const CURSOR_SLIDE_MAX_COL_DELTA: f32 = 8.0;
/// AX 同步节拍。上限即外部 AX 覆写（语音工具改写命令行）的最大发现延迟；
/// 每拍只有几次 objc 调用，无内容变化时不触发重绘。
const AX_SYNC_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug)]
pub(crate) struct TerminalExitedEvent;

#[derive(Clone, Copy, Debug)]
pub(crate) struct TabUploadStateChangedEvent;

pub(crate) struct ActiveImagePaste {
    pub(crate) id: u64,
    pub(crate) host: String,
    pub(crate) status_text: String,
    pub(crate) ssh_pid: i32,
    pub(crate) cancel: Arc<UploadCancelToken>,
    _task: Task<()>,
}

pub(crate) struct ImagePasteNotice {
    pub(crate) id: u64,
    pub(crate) message: String,
    pub(crate) is_error: bool,
    _clear_task: Task<()>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct GridSize {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
}

impl Default for GridSize {
    fn default() -> Self {
        Self {
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }

    fn screen_lines(&self) -> usize {
        self.rows as usize
    }

    fn columns(&self) -> usize {
        self.cols as usize
    }
}

#[derive(Clone)]
enum PendingTerminalEvent {
    ClipboardStore(ClipboardType, String),
    ClipboardLoad(
        ClipboardType,
        Arc<dyn Fn(&str) -> String + Sync + Send + 'static>,
    ),
    Scroll {
        region_top: usize,
        region_bottom: usize,
        delta: i32,
    },
    Erase {
        region_top: usize,
        region_bottom: usize,
    },
}

#[derive(Clone)]
pub(crate) struct TitleTrackingListener {
    pub(crate) title: Arc<Mutex<Option<String>>>,
    pub(crate) writer: Option<PtyWriteHandle>,
    pending_events: Arc<Mutex<Vec<PendingTerminalEvent>>>,
    /// 当前是否存有 SIXEL 图片。无图时直接丢弃高频 `Scroll`/`Erase` 事件，
    /// 避免刷屏输出下每行换行都抢锁与堆 push。
    has_images: Arc<AtomicBool>,
}

impl EventListener for TitleTrackingListener {
    fn send_event(&self, event: AlacTermEvent) {
        let queued = match event {
            AlacTermEvent::Title(title) => return *self.title.lock() = Some(title),
            AlacTermEvent::ResetTitle => return *self.title.lock() = None,
            AlacTermEvent::PtyWrite(text) => {
                if let Some(writer) = &self.writer {
                    writer.write(text.as_bytes());
                }
                return;
            }
            AlacTermEvent::ClipboardStore(c, text) => PendingTerminalEvent::ClipboardStore(c, text),
            AlacTermEvent::ClipboardLoad(c, fmt) => PendingTerminalEvent::ClipboardLoad(c, fmt),
            AlacTermEvent::Scroll {
                region_top,
                region_bottom,
                delta,
            } if self.has_images.load(Ordering::Relaxed) => PendingTerminalEvent::Scroll {
                region_top,
                region_bottom,
                delta,
            },
            AlacTermEvent::Erase {
                region_top,
                region_bottom,
            } if self.has_images.load(Ordering::Relaxed) => PendingTerminalEvent::Erase {
                region_top,
                region_bottom,
            },
            _ => return,
        };
        self.pending_events.lock().push(queued);
    }
}

/// 键入 → 回显的延迟探针与 PTY 摄取采样（纯诊断数据，仅 `--input-log-file` 开启时使用）。
#[derive(Debug)]
struct LatencyDiagnostics {
    pty_sample_started_at: Instant,
    pty_sample_bytes: usize,
    pty_sample_chunks: usize,
    last_pty_chunk_at: Option<Instant>,
    enter_seq: u64,
    enter_probe: Option<EnterLatencyProbe>,
}

#[derive(Clone, Copy, Debug)]
struct EnterLatencyProbe {
    id: u64,
    keydown_at: Instant,
    write_done_at: Option<Instant>,
    first_pty_at: Option<Instant>,
}

impl LatencyDiagnostics {
    fn new() -> Self {
        Self {
            pty_sample_started_at: Instant::now(),
            pty_sample_bytes: 0,
            pty_sample_chunks: 0,
            last_pty_chunk_at: None,
            enter_seq: 0,
            enter_probe: None,
        }
    }

    fn log_probe(
        logger: &InputLogger,
        event: &str,
        probe: EnterLatencyProbe,
        at: Instant,
        extra: serde_json::Value,
    ) {
        let ms = |a: Instant, b: Instant| a.saturating_duration_since(b).as_millis();
        logger.log_event(
            event,
            json!({
                "probe_id": probe.id,
                "keydown_to_now_ms": ms(at, probe.keydown_at),
                "keydown_to_write_ms": probe.write_done_at.map(|t| ms(t, probe.keydown_at)),
                "write_to_now_ms": probe.write_done_at.map(|t| ms(at, t)),
                "keydown_to_first_pty_ms": probe.first_pty_at.map(|t| ms(t, probe.keydown_at)),
                "first_pty_to_now_ms": probe.first_pty_at.map(|t| ms(at, t)),
                "extra": extra,
            }),
        );
    }

    fn start_enter(&mut self, logger: Option<&InputLogger>, input_line: &str) -> Option<u64> {
        let logger = logger?;
        let now = Instant::now();
        if let Some(prev) = self.enter_probe.take() {
            Self::log_probe(
                logger,
                "enter_latency_abandoned",
                prev,
                now,
                json!({ "reason": "superseded_by_new_enter" }),
            );
        }
        self.enter_seq = self.enter_seq.saturating_add(1);
        let probe = EnterLatencyProbe {
            id: self.enter_seq,
            keydown_at: now,
            write_done_at: None,
            first_pty_at: None,
        };
        Self::log_probe(
            logger,
            "enter_latency_start",
            probe,
            now,
            json!({ "input_line": summarize_text_for_trace(input_line) }),
        );
        self.enter_probe = Some(probe);
        Some(probe.id)
    }

    fn mark_write_done(&mut self, logger: Option<&InputLogger>, probe_id: u64, bytes_len: usize) {
        if let Some(probe) = self.enter_probe.as_mut()
            && probe.id == probe_id
            && probe.write_done_at.is_none()
        {
            let now = Instant::now();
            probe.write_done_at = Some(now);
            if let Some(logger) = logger {
                Self::log_probe(
                    logger,
                    "enter_latency_write_done",
                    *probe,
                    now,
                    json!({ "bytes_len": bytes_len }),
                );
            }
        }
    }

    fn mark_first_pty(&mut self, logger: Option<&InputLogger>) {
        if let Some(probe) = self.enter_probe.as_mut()
            && probe.write_done_at.is_some()
            && probe.first_pty_at.is_none()
        {
            let now = Instant::now();
            probe.first_pty_at = Some(now);
            if let Some(logger) = logger {
                Self::log_probe(logger, "enter_latency_first_pty", *probe, now, json!({}));
            }
        }
    }

    fn mark_first_paint(&mut self, logger: Option<&InputLogger>) {
        if self.enter_probe.is_some_and(|p| p.first_pty_at.is_some())
            && let Some(probe) = self.enter_probe.take()
            && let Some(logger) = logger
        {
            Self::log_probe(
                logger,
                "enter_latency_first_paint",
                probe,
                Instant::now(),
                json!({}),
            );
        }
    }

    fn record_pty_chunk(&mut self, logger: &InputLogger, chunk_len: usize) {
        let now = Instant::now();
        if let Some(last) = self.last_pty_chunk_at {
            let gap = now.saturating_duration_since(last);
            if gap >= Duration::from_millis(800) {
                logger.log_event(
                    "pty_ingest_gap",
                    json!({ "gap_ms": gap.as_millis(), "chunk_len": chunk_len }),
                );
            }
        }
        self.last_pty_chunk_at = Some(now);
        self.pty_sample_bytes += chunk_len;
        self.pty_sample_chunks += 1;
        let window = now.saturating_duration_since(self.pty_sample_started_at);
        if window >= Duration::from_millis(500) {
            let window_ms = window.as_millis().max(1);
            let bytes = self.pty_sample_bytes as u128;
            let chunks = self.pty_sample_chunks as u128;
            logger.log_event(
                "pty_ingest_sample",
                json!({
                    "window_ms": window_ms,
                    "bytes": bytes,
                    "chunks": chunks,
                    "bytes_per_sec": bytes.saturating_mul(1000) / window_ms,
                    "chunks_per_sec": chunks.saturating_mul(1000) / window_ms,
                }),
            );
            self.pty_sample_started_at = now;
            self.pty_sample_bytes = 0;
            self.pty_sample_chunks = 0;
        }
    }
}

/// 光标滑动动画的全部状态（ARCH-3）。
pub(crate) struct CursorSlide {
    enabled: bool,
    initialized: bool,
    visual_row: usize,
    anim_from_col: f32,
    anim_to_col: f32,
    anim_started_at: Option<Instant>,
}

impl CursorSlide {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            initialized: false,
            visual_row: 0,
            anim_from_col: 0.0,
            anim_to_col: 0.0,
            anim_started_at: None,
        }
    }

    pub(crate) fn visual_state(
        &self,
        fallback_row: usize,
        fallback_col: usize,
    ) -> (usize, f32, bool) {
        if !self.enabled || !self.initialized {
            return (fallback_row, fallback_col as f32, false);
        }
        let now = Instant::now();
        (
            self.visual_row,
            self.visual_col_at(now),
            self.animation_active_at(now),
        )
    }

    pub(crate) fn anim_from_col(&self) -> f32 {
        self.anim_from_col
    }

    fn snap_to(&mut self, row: usize, col: f32) {
        self.initialized = true;
        self.visual_row = row;
        self.anim_from_col = col;
        self.anim_to_col = col;
        self.anim_started_at = None;
    }

    fn update_target(&mut self, row: usize, col: usize) {
        let target_col = col as f32;
        let now = Instant::now();
        if !self.enabled || !self.initialized {
            self.snap_to(row, target_col);
            return;
        }
        let current_col = self.visual_col_at(now);
        if self.visual_row != row || (target_col - current_col).abs() > CURSOR_SLIDE_MAX_COL_DELTA {
            self.snap_to(row, target_col);
            return;
        }
        if (target_col - self.anim_to_col).abs() < f32::EPSILON {
            if !self.animation_active_at(now) {
                self.snap_to(row, target_col);
            } else {
                self.visual_row = row;
            }
            return;
        }
        self.visual_row = row;
        self.anim_from_col = current_col;
        self.anim_to_col = target_col;
        self.anim_started_at = Some(now);
    }

    fn visual_col_at(&self, now: Instant) -> f32 {
        let Some(started_at) = self.anim_started_at else {
            return self.anim_to_col;
        };
        let p = (now.saturating_duration_since(started_at).as_millis() as f32
            / CURSOR_SLIDE_DURATION.as_millis().max(1) as f32)
            .clamp(0.0, 1.0);
        self.anim_from_col + (self.anim_to_col - self.anim_from_col) * (p * (2.0 - p))
    }

    fn animation_active_at(&self, now: Instant) -> bool {
        self.anim_started_at.is_some_and(|t| {
            now.saturating_duration_since(t) < CURSOR_SLIDE_DURATION
                && (self.anim_to_col - self.anim_from_col).abs() >= f32::EPSILON
        })
    }
}

/// 鼠标选区状态机（ARCH-3）。
#[derive(Default)]
pub(crate) struct SelectionState {
    mode_active: bool,
    button: Option<gpui::MouseButton>,
    anchor: Option<SelectionPoint>,
    focus: Option<SelectionPoint>,
}

impl SelectionState {
    pub(crate) fn is_dragging(&self) -> bool {
        self.mode_active
    }

    pub(crate) fn drag_button(&self) -> Option<gpui::MouseButton> {
        self.button
    }

    pub(crate) fn start(&mut self, point: SelectionPoint, button: gpui::MouseButton) {
        self.mode_active = true;
        self.button = Some(button);
        self.anchor = Some(point);
        self.focus = Some(point);
    }

    pub(crate) fn update_focus(&mut self, point: SelectionPoint) -> bool {
        if self.focus == Some(point) {
            return false;
        }
        self.focus = Some(point);
        true
    }

    pub(crate) fn finish_drag(&mut self) {
        self.mode_active = false;
        self.button = None;
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn bounds(&self) -> Option<(SelectionPoint, SelectionPoint)> {
        Some(crate::grid_cells::normalize_selection_bounds(
            self.anchor?,
            self.focus?,
        ))
    }
}

pub(crate) struct AgentTerminal {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) term: Term<TitleTrackingListener>,
    pub(crate) processor: Processor<StdSyncHandler>,
    sixel_parser: SixelStreamParser,
    pub(crate) grid_size: GridSize,
    /// Arc 包裹（PERF-1a）：render 每帧要把快照递进两层 canvas 闭包，
    /// 深拷贝一个 300×80 网格是每帧约 5 万次 cell 级堆克隆，Arc 克隆是 8 字节。
    pub(crate) snapshot: Arc<ScreenSnapshot>,
    pub(crate) images: TerminalImages,
    pub(crate) cursor_shape: CursorShape,
    pub(crate) force_vertical_cursor: bool,
    pub(crate) cursor_trail_enabled: bool,
    pub(crate) convenience_state: ConvenienceState,
    pub(crate) option_as_meta: bool,
    pub(crate) cursor_slide: CursorSlide,
    pub(crate) shell: String,
    pub(crate) terminal_title: Arc<Mutex<Option<String>>>,
    pub(crate) show_status_bar: bool,
    pub(crate) theme: Theme,
    pub(crate) font_family: String,
    pub(crate) font_fallbacks: Option<FontFallbacks>,
    /// CLI 传入的 fallback 原始表；后台字体扫描完成后用它重建完整 fallback 链。
    cli_font_fallbacks: Vec<String>,
    /// 首窗口用的是保守 fallback 表（PERF-2）；扫描完成后换装一次并复位。
    font_fallbacks_pending_rescan: bool,
    pub(crate) forced_double_width_chars: HashSet<char>,
    pub(crate) font_size: Pixels,
    pub(crate) cell_width: Pixels,
    pty_pixel_size: PtyPixelSize,
    pub(crate) master: Option<Arc<Mutex<Box<dyn MasterPty + Send>>>>,
    pub(crate) writer: Option<PtyWriteHandle>,
    pub(crate) child: Option<Arc<Mutex<Box<dyn Child + Send>>>>,
    pub(crate) input_mirror: InputLineMirror,
    pub(crate) ime_marked_text: Option<String>,
    pub(crate) input_trace: bool,
    pub(crate) input_logger: Option<InputLogger>,
    pub(crate) last_local_key_event_at: Option<Instant>,
    pub(crate) last_focus_in_at: Option<Instant>,
    latency: LatencyDiagnostics,
    pub(crate) mouse_scroll_accum_x: f32,
    pub(crate) mouse_scroll_accum_y: f32,
    pub(crate) last_mouse_report: Option<(usize, usize, u8)>,
    pub(crate) focus_activation_mouse: FocusActivationMouseGuard,
    pub(crate) external_file_drag: ExternalFileDragState,
    pub(crate) selection: SelectionState,
    pub(crate) canvas_bounds: Arc<Mutex<Option<Bounds<Pixels>>>>,
    pub(crate) row_render_cache: Arc<Mutex<RowRenderCache>>,
    color_lut: ColorLut,
    next_row_generation: u64,
    snapshot_dirty: bool,
    last_snapshot_display_offset: usize,
    url_scan_scratch: String,
    pub(crate) last_window_title: String,
    ax_initialized_view: Option<usize>,
    has_images: Arc<AtomicBool>,
    pub(crate) paste_guard_prompt_open: bool,
    pub(crate) next_image_paste_id: u64,
    pub(crate) active_image_paste: Option<ActiveImagePaste>,
    pub(crate) image_paste_notice: Option<ImagePasteNotice>,
    pub(crate) debug: SharedDebugState,
    /// debug HTTP 是否真的在跑：为 false 时跳过每 batch 的整屏文本行重建（PERF-3）。
    debug_http_enabled: bool,
    /// 进程级 debug server 上本 tab 的会话句柄，Drop 即注销（SEC-4）。
    _debug_http_tab: Option<DebugTabHandle>,
    pending_term_events: Arc<Mutex<Vec<PendingTerminalEvent>>>,
    _subscriptions: Vec<Subscription>,
    pub(crate) input_method_watch_task: Option<Task<Result<()>>>,
    _background_tasks: Vec<Task<Result<()>>>,
}

impl AgentTerminal {
    pub(crate) fn new_embedded(
        window: &mut Window,
        cx: &mut Context<Self>,
        cli: CliOptions,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let font_size = DEFAULT_FONT_SIZE;
        let font_fallbacks = parse_font_fallbacks(&cli.font_fallbacks);
        let font_fallbacks_pending_rescan = !crate::font_fallback::background_scan_complete();
        let forced_double_width_chars = parse_double_width_chars(&cli.double_width_chars);
        let cell_width =
            measure_cell_width(window, &cli.font_family, font_fallbacks.as_ref(), font_size);
        let line_height = line_height_for(font_size);
        let grid_size = compute_grid_size(
            window.viewport_size(),
            cell_width,
            line_height,
            cli.show_status_bar,
        );
        let pty_pixel_size = pty_pixel_size_for_grid(grid_size, cell_width, line_height);

        let terminal_title = Arc::new(Mutex::new(None));
        let pending_term_events = Arc::new(Mutex::new(Vec::new()));
        let has_images = Arc::new(AtomicBool::new(false));
        let (shell, master, writer, child, output_rx, recycle_tx, debug) = match PtySession::spawn(
            grid_size.rows,
            grid_size.cols,
            pty_pixel_size.width,
            pty_pixel_size.height,
        ) {
            Ok(session) => {
                let shell = session.shell.clone();
                let debug =
                    SharedDebugState::new(shell.clone(), "connected".to_string(), grid_size);
                (
                    shell,
                    Some(session.master),
                    Some(PtyWriteHandle::spawn(session.writer)),
                    Some(session.child),
                    Some(session.output_rx),
                    Some(session.recycle_tx),
                    debug,
                )
            }
            Err(err) => {
                let msg = format!("failed to start shell: {err:#}");
                let debug = SharedDebugState::new("<none>".to_string(), msg.clone(), grid_size);
                debug.set_error(msg);
                (String::from("<none>"), None, None, None, None, None, debug)
            }
        };
        let term = Term::new(
            Config {
                ambiguous_wide: matches!(cli.ambiguous_width, AmbiguousWidth::Double),
                kitty_keyboard: true,
                ..Config::default()
            },
            &grid_size,
            TitleTrackingListener {
                title: terminal_title.clone(),
                writer: writer.clone(),
                pending_events: pending_term_events.clone(),
                has_images: has_images.clone(),
            },
        );

        // 默认不启动 debug HTTP：该接口可往 PTY 注入任意命令。
        let (debug_input_rx, debug_http_tab) = if cli.debug_http {
            match DebugHttpConfig::new(cli.debug_http_token.clone(), cli.debug_http_allow_remote) {
                Some(config) => {
                    eprintln!(
                        "debug http enabled; authenticate with header \"X-Debug-Token: {}\"",
                        config.token()
                    );
                    let (sink, rx) = DebugInputSink::channel();
                    let tab = register_debug_http_tab(debug.clone(), Some(sink), config);
                    (Some(rx), Some(tab))
                }
                None => {
                    let msg = "refusing to start debug server: could not read /dev/urandom \
                               to generate an auth token (pass --debug-http-token to supply one)";
                    eprintln!("{msg}");
                    debug.set_error(msg);
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        let input_logger = cli.input_log_file.as_ref().and_then(|path| {
            match InputLogger::new(path, cli.input_log_raw) {
                Ok(logger) => {
                    logger.log_event(
                        "logger_started",
                        json!({ "path": path.to_string_lossy(), "raw": cli.input_log_raw, "shell": shell }),
                    );
                    Some(logger)
                }
                Err(err) => {
                    debug.set_error(format!(
                        "failed to open input log file {}: {err}",
                        path.to_string_lossy()
                    ));
                    None
                }
            }
        });

        let mut this = Self {
            focus_handle,
            term,
            processor: Processor::new(),
            sixel_parser: SixelStreamParser::default(),
            grid_size,
            snapshot: Arc::new(ScreenSnapshot::default()),
            images: TerminalImages::new(),
            cursor_shape: CursorShape::Block,
            force_vertical_cursor: cli.force_vertical_cursor,
            cursor_slide: CursorSlide::new(!cli.no_cursor_slide),
            cursor_trail_enabled: cli.cursor_trail,
            convenience_state: ConvenienceState::new(),
            option_as_meta: !cli.no_option_as_meta,
            shell,
            terminal_title,
            show_status_bar: cli.show_status_bar,
            theme: cli.theme,
            font_family: cli.font_family.clone(),
            font_fallbacks,
            cli_font_fallbacks: cli.font_fallbacks.clone(),
            font_fallbacks_pending_rescan,
            forced_double_width_chars,
            font_size,
            cell_width,
            pty_pixel_size,
            master,
            writer,
            child,
            input_mirror: InputLineMirror::new(),
            ime_marked_text: None,
            input_trace: env_flag_enabled(INPUT_TRACE_ENV),
            input_logger,
            last_local_key_event_at: None,
            last_focus_in_at: None,
            latency: LatencyDiagnostics::new(),
            mouse_scroll_accum_x: 0.0,
            mouse_scroll_accum_y: 0.0,
            last_mouse_report: None,
            focus_activation_mouse: FocusActivationMouseGuard::default(),
            external_file_drag: ExternalFileDragState::default(),
            selection: SelectionState::default(),
            canvas_bounds: Arc::new(Mutex::new(None)),
            row_render_cache: Arc::new(Mutex::new(RowRenderCache::default())),
            color_lut: ColorLut::default(),
            next_row_generation: 1,
            snapshot_dirty: true,
            last_snapshot_display_offset: 0,
            url_scan_scratch: String::new(),
            last_window_title: String::new(),
            ax_initialized_view: None,
            has_images,
            paste_guard_prompt_open: false,
            next_image_paste_id: 1,
            active_image_paste: None,
            image_paste_notice: None,
            debug,
            debug_http_enabled: debug_http_tab.is_some(),
            _debug_http_tab: debug_http_tab,
            pending_term_events,
            _subscriptions: Vec::new(),
            input_method_watch_task: None,
            _background_tasks: Vec::new(),
        };

        this.refresh_snapshot();
        this._subscriptions = vec![
            cx.observe_window_bounds(window, |this, window, cx| {
                this.sync_grid_to_window(window);
                cx.notify();
            }),
            cx.observe_window_activation(window, |_, _, cx| cx.notify()),
            cx.on_focus(&this.focus_handle, window, |this, window, cx| {
                this.last_focus_in_at = Some(Instant::now());
                this.start_input_method_listener(cx);
                if this.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                    this.write_bytes(b"\x1b[I");
                }
                this.refresh_ime_context(window, cx);
            }),
            cx.on_focus_out(&this.focus_handle, window, |this, _, window, cx| {
                this.stop_input_method_listener();
                this.focus_activation_mouse.clear();
                this.flush_ime_context(window, cx);
                if this.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                    this.write_bytes(b"\x1b[O");
                }
            }),
        ];
        this.sync_grid_to_window(window);

        // ARCH-4：AX 同步放在独立周期任务，保持 render 只读并固定外部 AX 覆写发现延迟上限。
        this._background_tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(AX_SYNC_INTERVAL).await;
                    this.update_in(cx, |this, window, cx| {
                        this.sync_ax_and_input_state(window, cx);
                    })?;
                }
            }));

        if let Some(rx) = output_rx {
            this._background_tasks.push(cx.spawn(async move |this, cx| {
                while let Ok(bytes) = rx.recv().await {
                    let mut batch = vec![bytes];
                    let mut batch_bytes = batch[0].len();
                    while batch.len() < MAX_PTY_BATCH_CHUNKS && batch_bytes < MAX_PTY_BATCH_BYTES {
                        let Ok(next) = rx.try_recv() else { break };
                        batch_bytes = batch_bytes.saturating_add(next.len());
                        batch.push(next);
                    }
                    this.update(cx, |this, cx| {
                        this.ingest_batch(cx, &batch);
                        this.mark_enter_latency_first_paint();
                        cx.notify();
                    })?;
                    if let Some(recycle) = &recycle_tx {
                        for chunk in batch {
                            if recycle.try_send(chunk).is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = this.update(cx, |this, cx| {
                    if let Some(active) = this.active_image_paste.take() {
                        active.cancel.cancel();
                        cx.emit(TabUploadStateChangedEvent);
                    }
                    this.debug.set_note(Some("shell exited".to_string()));
                    // 及时 try_wait 回收已退出子进程，防止僵尸堆积。
                    if let Some(child) = &this.child {
                        let _ = child.lock().try_wait();
                    }
                    cx.emit(TerminalExitedEvent);
                    cx.notify();
                });
                Ok(())
            }));
        }

        if let Some(rx) = debug_input_rx {
            this._background_tasks.push(cx.spawn(async move |this, cx| {
                while let Ok(bytes) = rx.recv().await {
                    this.update(cx, |this, cx| {
                        this.write_bytes(&bytes);
                        this.input_mirror.apply_terminal_bytes(&bytes);
                        cx.notify();
                    })?;
                }
                Ok(())
            }));
        }

        this
    }

    pub(crate) fn ingest_batch(&mut self, cx: &mut Context<Self>, chunks: &[Vec<u8>]) {
        if chunks.is_empty() {
            return;
        }

        self.mark_enter_latency_first_pty();
        let mut total_bytes = 0usize;
        for chunk in chunks {
            let mut sixel_actions = Vec::new();
            self.sixel_parser
                .advance_with(chunk, |action| match action {
                    SixelStreamActionRef::Bytes(bytes) => {
                        self.processor.advance(&mut self.term, bytes);
                    }
                    SixelStreamActionRef::Sixel(payload) => {
                        sixel_actions.push(SixelPending::Sixel(payload));
                    }
                    SixelStreamActionRef::TmuxPassthrough { payload, raw } => {
                        sixel_actions.push(SixelPending::TmuxPassthrough { payload, raw });
                    }
                    SixelStreamActionRef::UnknownDcs(raw) => {
                        self.processor.advance(&mut self.term, &raw);
                    }
                });
            for pending in sixel_actions {
                match pending {
                    SixelPending::Sixel(payload) => {
                        let (row, col) = self.current_cursor_anchor();
                        if let Some(image) = decode_sixel_payload(row, col, &payload) {
                            self.store_sixel_image(image);
                        }
                    }
                    SixelPending::TmuxPassthrough { payload, raw } => {
                        let (row, col) = self.current_cursor_anchor();
                        if let Some(image) = decode_tmux_passthrough_sixel(row, col, &payload) {
                            self.store_sixel_image(image);
                        } else {
                            self.processor.advance(&mut self.term, &raw);
                        }
                    }
                }
            }
            total_bytes = total_bytes.saturating_add(chunk.len());
            if let Some(logger) = &self.input_logger {
                self.latency.record_pty_chunk(logger, chunk.len());
            }
        }
        if total_bytes > 0 {
            self.debug.record_bytes_from_pty(total_bytes);
        }
        self.process_pending_terminal_events(cx);
        self.snapshot_dirty = true;
        // 开启 --debug-http 时需立即同步整屏快照供外部轮询；默认关闭时推迟到
        // 下一次 render/读取快照时再合并重建，避免两帧之间白重建上百次快照。
        if self.debug_http_enabled {
            self.ensure_snapshot_fresh();
        }
    }

    pub(crate) fn ensure_snapshot_fresh(&mut self) {
        if self.snapshot_dirty {
            self.refresh_snapshot();
        }
    }

    /// 结算当前排队的全部 Scroll/Erase 图片事件，按顺序返回非图片事件（Clipboard 等）。
    fn drain_image_events(&mut self) -> Vec<PendingTerminalEvent> {
        let pending = {
            let mut guard = self.pending_term_events.lock();
            if guard.is_empty() {
                return Vec::new();
            }
            std::mem::take(&mut *guard)
        };
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let mut kept = Vec::new();
        let mut coalesced: Option<(usize, usize, i32)> = None;
        for event in pending {
            match event {
                PendingTerminalEvent::Scroll {
                    region_top,
                    region_bottom,
                    delta,
                } => {
                    if let Some((top, bottom, acc)) = coalesced.as_mut()
                        && *top == region_top
                        && *bottom == region_bottom
                    {
                        *acc = acc.saturating_add(delta);
                    } else {
                        if let Some((t, b, acc)) = coalesced.take() {
                            self.images.scroll_region(t, b, acc, alt);
                        }
                        coalesced = Some((region_top, region_bottom, delta));
                    }
                }
                PendingTerminalEvent::Erase {
                    region_top,
                    region_bottom,
                } => {
                    if let Some((t, b, acc)) = coalesced.take() {
                        self.images.scroll_region(t, b, acc, alt);
                    }
                    self.images.erase_region(region_top, region_bottom, alt);
                }
                other => kept.push(other),
            }
        }
        if let Some((t, b, acc)) = coalesced {
            self.images.scroll_region(t, b, acc, alt);
        }
        self.has_images
            .store(!self.images.is_empty(), Ordering::Relaxed);
        kept
    }

    fn process_pending_terminal_events(&mut self, cx: &mut Context<Self>) {
        for event in self.drain_image_events() {
            match event {
                PendingTerminalEvent::ClipboardStore(clipboard, text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.debug
                        .set_note(Some(format!("osc52 copied to {clipboard:?}")));
                }
                PendingTerminalEvent::ClipboardLoad(clipboard, format) => {
                    let text = cx
                        .read_from_clipboard()
                        .and_then(|item| item.text())
                        .unwrap_or_default();
                    self.debug
                        .set_note(Some(format!("osc52 loaded from {clipboard:?}")));
                    self.write_bytes(format(&text).as_bytes());
                }
                _ => {}
            }
        }
    }

    /// 图片入库前（DSP-1）与 resize 后（DSP-3）立刻结算 Scroll/Erase，Clipboard 事件留回队列。
    fn drain_pending_image_events(&mut self) {
        let kept = self.drain_image_events();
        if !kept.is_empty() {
            let mut guard = self.pending_term_events.lock();
            let arrived_meanwhile = std::mem::take(&mut *guard);
            *guard = kept;
            guard.extend(arrived_meanwhile);
        }
    }

    fn store_sixel_image(&mut self, image: SixelImage) {
        // DSP-1：先把入库前积累的 Scroll/Erase 结算掉，它们属于旧内容，
        // 不该作用到马上要入库的这张图片上。
        self.drain_pending_image_events();
        let alt_screen = self.term.mode().contains(TermMode::ALT_SCREEN);
        let (width, height, row, col) = (image.width, image.height, image.row, image.col);
        let cell_width = self.cell_width;
        let line_height = self.line_height();
        let stored = self.images.store(
            image,
            cell_width,
            line_height,
            alt_screen,
            &mut self.processor,
            &mut self.term,
        );
        self.has_images
            .store(!self.images.is_empty(), Ordering::Relaxed);
        if stored {
            self.debug.set_note(Some(format!(
                "sixel image {}x{} at {},{}",
                width, height, row, col
            )));
        } else {
            self.debug.set_error(format!(
                "invalid sixel image {}x{} at {},{}",
                width, height, row, col
            ));
        }
    }

    fn current_cursor_anchor(&self) -> (usize, usize) {
        let content = self.term.renderable_content();
        let row = (content.cursor.point.line.0 + content.display_offset as i32).max(0) as usize;
        let col = content.cursor.point.column.0;
        (
            row.min(self.grid_size.rows.saturating_sub(1) as usize),
            col.min(self.grid_size.cols.saturating_sub(1) as usize),
        )
    }

    pub(crate) fn refresh_snapshot(&mut self) {
        let (rows, cols) = (self.grid_size.rows as usize, self.grid_size.cols as usize);
        let colors_changed = self.color_lut.sync(self.term.colors());
        let display_offset = self.term.grid().display_offset();
        let alt_screen = self.term.mode().contains(TermMode::ALT_SCREEN);
        let must_rebuild_all = colors_changed
            || self.snapshot.cells.len() != rows
            || self.snapshot.cells.first().is_none_or(|r| r.len() != cols)
            || self.snapshot.alt_screen != alt_screen
            || self.last_snapshot_display_offset != display_offset;

        let damaged_rows = match (must_rebuild_all, self.term.damage()) {
            (false, TermDamage::Partial(iter)) => {
                let mut list = Vec::new();
                for bounds in iter {
                    if bounds.line < rows && list.last().copied() != Some(bounds.line) {
                        list.push(bounds.line);
                    }
                }
                Some(list)
            }
            _ => None,
        };
        self.term.reset_damage();

        let next_rows = match damaged_rows {
            None => (0..rows)
                .map(|r| self.build_row_snapshot(r, cols, display_offset))
                .collect(),
            Some(damaged) if damaged.is_empty() => self.snapshot.cells.clone(),
            Some(damaged) => {
                let mut rows_vec = self.snapshot.cells.clone();
                for r in damaged {
                    rows_vec[r] = self.build_row_snapshot(r, cols, display_offset);
                }
                rows_vec
            }
        };

        let content = self.term.renderable_content();
        let cursor = content.cursor;
        let cursor_row = (cursor.point.line.0 + content.display_offset as i32)
            .clamp(0, rows.saturating_sub(1) as i32) as usize;
        let cursor_col = cursor.point.column.0.min(cols.saturating_sub(1));
        self.cursor_shape = if self.force_vertical_cursor && cursor.shape != CursorShape::Hidden {
            CursorShape::Beam
        } else {
            cursor.shape
        };
        self.cursor_slide.update_target(cursor_row, cursor_col);

        self.snapshot = Arc::new(ScreenSnapshot {
            cells: next_rows,
            cursor_row,
            cursor_col,
            cursor_visible: cursor.shape != CursorShape::Hidden,
            alt_screen,
        });
        self.last_snapshot_display_offset = display_offset;
        self.snapshot_dirty = false;

        if self.debug_http_enabled || self.show_status_bar {
            let screen_lines = if self.debug_http_enabled {
                snapshot_to_lines(&self.snapshot)
            } else {
                Vec::new()
            };
            self.debug
                .update_screen_snapshot(self.grid_size, cursor_row, cursor_col, screen_lines);
        }
    }

    fn alloc_row_generation(&mut self) -> u64 {
        let generation = self.next_row_generation;
        self.next_row_generation = self.next_row_generation.wrapping_add(1).max(1);
        generation
    }

    fn build_row_snapshot(
        &mut self,
        viewport_row: usize,
        cols: usize,
        display_offset: usize,
    ) -> Arc<RowSnapshot> {
        let generation = self.alloc_row_generation();
        let line = Line(viewport_row as i32 - display_offset as i32);
        snapshot_grid_row(
            &self.term.grid()[line],
            cols,
            &self.color_lut,
            &self.forced_double_width_chars,
            generation,
            Some(&mut self.url_scan_scratch),
        )
    }

    pub(crate) fn measure_current_cell_width(&self, window: &mut Window) -> Pixels {
        measure_cell_width(
            window,
            &self.font_family,
            self.font_fallbacks.as_ref(),
            self.font_size,
        )
    }

    pub(crate) fn sync_grid_to_window(&mut self, window: &mut Window) {
        let cell_width = self.measure_current_cell_width(window);
        let viewport = window.viewport_size();
        let new_grid = compute_grid_size(
            viewport,
            cell_width,
            self.line_height(),
            self.show_status_bar,
        );
        self.cell_width = cell_width;
        let pty_pixel_size = pty_pixel_size_for_grid(new_grid, cell_width, self.line_height());
        self.apply_grid_size(new_grid, pty_pixel_size);
    }

    pub(crate) fn line_height(&self) -> Pixels {
        line_height_for(self.font_size)
    }

    pub(crate) fn refresh_convenience_state(&mut self, cx: &mut Context<Self>) {
        if self.convenience_state.refresh_input_mode() {
            cx.notify();
        }
    }

    /// 双向 AX 同步 + 输入法状态刷新（周期任务驱动，见 `_ax_sync_task`）。
    ///
    /// 读方向：发现外部工具经 AX 改写的输入行并回写模型；写方向：把影子输入行
    /// 发布给 AX。二者都可能改 `self`，所以它们必须待在 update 路径而不是 render 里。
    fn sync_ax_and_input_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 失焦/后台 tab 不拥有窗口焦点，跳过原生 AX 轮询，避免 N 个 tab 每 100ms 互抢共享 NSView。
        if self.focus_handle.is_focused(window) {
            let model_cursor_utf16 = self.input_mirror.cursor_utf16();
            let allow_ax_override = self.allow_ax_override();
            let (last_published_line, last_published_cursor) = self.input_mirror.last_published();
            let sync_result = crate::macos_ax::sync_native_ax_input_view(
                window,
                &mut self.ax_initialized_view,
                self.input_mirror.line(),
                model_cursor_utf16,
                last_published_line,
                last_published_cursor,
                allow_ax_override,
            );
            if let Some(state) = sync_result.override_from_ax
                && self.apply_external_ax_input_state(state)
            {
                cx.notify();
            }
            if sync_result.published_model {
                let published_line = self.input_mirror.line().to_string();
                self.input_mirror
                    .mark_published(published_line, model_cursor_utf16);
            }
            if self.convenience_state.refresh_input_mode_if_due() {
                cx.notify();
            }
        }

        // PERF-2：首窗口用保守 fallback 表先开画，后台字体扫描完成后在这里
        // 换装一次完整表（同一节拍任务，无需额外调度）。
        if self.font_fallbacks_pending_rescan && crate::font_fallback::background_scan_complete() {
            self.font_fallbacks_pending_rescan = false;
            self.font_fallbacks = parse_font_fallbacks(&self.cli_font_fallbacks);
            self.sync_grid_to_window(window);
            cx.notify();
        }
    }

    pub(crate) fn restore_focus_and_ime_context(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.start_input_method_listener(cx);
        self.refresh_ime_context(window, cx);
    }

    fn refresh_ime_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 提交而不是丢弃：这条路径也覆盖"组合中点击终端"（on_mouse_down →
        // restore_focus_and_ime_context），而 macOS 的惯例（Terminal.app / TextEdit）
        // 是点击时提交已敲的内容。下面的 sync(…, true) 会 discardMarkedText，
        // 所以平台侧不会再重复提交一次。
        self.commit_ime_marked_text();
        input_method::sync_text_input_context_to_current_source(window, true);
        window.invalidate_character_coordinates();
        cx.notify();
        cx.on_next_frame(window, |this, window, cx| {
            this.refresh_convenience_state(cx);
            input_method::sync_text_input_context_to_current_source(window, false);
            window.invalidate_character_coordinates();
            cx.notify();
        });
    }

    /// 失焦时收尾 IME：先提交悬挂的组合文本，再让平台丢掉它的组合状态。
    ///
    /// 命名上曾经叫 discard，行为也真的是丢弃——但失焦丢掉用户已敲的一段拼音是数据
    /// 丢失，macOS 的文本控件在失焦时是提交的。
    fn flush_ime_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_ime_marked_text();
        input_method::discard_text_input_context_marked_text(window);
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn start_input_method_listener(&mut self, cx: &mut Context<Self>) {
        self.refresh_convenience_state(cx);

        if self
            .input_method_watch_task
            .as_ref()
            .is_some_and(|task| !task.is_ready())
        {
            return;
        }

        let Some(listener) = InputModeChangeListener::start() else {
            self.input_method_watch_task = None;
            return;
        };

        self.input_method_watch_task = Some(cx.spawn(async move |this, cx| {
            while listener.changed().await {
                this.update(cx, |this, cx| {
                    this.refresh_convenience_state(cx);
                })?;
            }
            Ok(())
        }));
    }

    fn stop_input_method_listener(&mut self) {
        self.input_method_watch_task.take();
    }

    pub(crate) fn adjust_font_size(&mut self, delta: Pixels, window: &mut Window) {
        let next_size = (self.font_size + delta)
            .max(MIN_FONT_SIZE)
            .min(MAX_FONT_SIZE);
        if next_size == self.font_size {
            return;
        }

        self.font_size = next_size;
        self.sync_grid_to_window(window);
    }

    pub(crate) fn apply_grid_size(&mut self, new_grid: GridSize, pty_pixel_size: PtyPixelSize) {
        if new_grid == self.grid_size && pty_pixel_size == self.pty_pixel_size {
            return;
        }

        let grid_changed = new_grid != self.grid_size;
        self.grid_size = new_grid;
        self.pty_pixel_size = pty_pixel_size;
        if grid_changed {
            self.term.resize(new_grid);
            // DSP-3：resize 触发行 reflow / 行进出 scrollback 时会发 Scroll/Erase
            // 事件。立刻结算而不是等下一次 PTY ingest，否则图片与其预留空白区在
            // 下一次输出到来之前一直脱节。
            self.drain_pending_image_events();
        }

        if let Some(master) = &self.master
            && let Err(err) = master.lock().resize(PtySize {
                rows: new_grid.rows,
                cols: new_grid.cols,
                pixel_width: pty_pixel_size.width,
                pixel_height: pty_pixel_size.height,
            })
        {
            self.debug.set_error(format!("pty resize failed: {err:#}"));
        }

        self.debug.record_resize();
        self.refresh_snapshot();
    }

    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        let Some(writer) = &self.writer else {
            self.debug
                .set_error("write skipped because PTY writer is unavailable");
            return;
        };

        // 投递即返回：真正的 write_all/flush 在专职写线程上，UI 线程不会被
        // "前台程序不读 stdin" 拖死。
        if writer.write(bytes) {
            self.debug.record_bytes_to_pty(bytes.len(), false);
        } else {
            self.debug
                .set_error("failed to enqueue input for the PTY writer");
        }
    }

    pub(crate) fn tab_title(&self) -> String {
        self.terminal_title
            .lock()
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| self.shell.clone())
    }

    pub(crate) fn capture_snapshot_data(&self, title: String) -> SnapshotTabData {
        let grid = self.term.grid();
        let mut lut = ColorLut::default();
        lut.sync(self.term.colors());
        let cols = grid.columns();
        let (top, bottom) = (grid.topmost_line().0, grid.bottommost_line().0);

        let lines = (top..=bottom)
            .enumerate()
            .map(|(idx, line_index)| {
                snapshot_grid_row(
                    &grid[Line(line_index)],
                    cols,
                    &lut,
                    &self.forced_double_width_chars,
                    idx as u64 + 1,
                    None,
                )
            })
            .collect();

        SnapshotTabData {
            title,
            lines: Arc::new(lines),
            cols,
            font_family: self.font_family.clone(),
            font_fallbacks: self.font_fallbacks.clone(),
            font_size: self.font_size,
            theme: self.theme,
        }
    }

    pub(crate) fn start_enter_latency_probe(&mut self, input_line: &str) -> Option<u64> {
        self.latency
            .start_enter(self.input_logger.as_ref(), input_line)
    }

    pub(crate) fn mark_enter_latency_write_done(&mut self, probe_id: u64, bytes_len: usize) {
        self.latency
            .mark_write_done(self.input_logger.as_ref(), probe_id, bytes_len);
    }

    pub(crate) fn mark_enter_latency_first_pty(&mut self) {
        self.latency.mark_first_pty(self.input_logger.as_ref());
    }

    pub(crate) fn mark_enter_latency_first_paint(&mut self) {
        self.latency.mark_first_paint(self.input_logger.as_ref());
    }

    pub(crate) fn is_input_locked(&self) -> bool {
        self.active_image_paste.is_some()
    }

    pub(crate) fn active_ssh_target(&self) -> Option<SshTarget> {
        #[cfg(unix)]
        {
            let fg_pgid = self.master.as_ref()?.lock().process_group_leader()?;
            detect_active_ssh_target(fg_pgid)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub(crate) fn set_image_paste_notice(
        &mut self,
        message: impl Into<String>,
        is_error: bool,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        if is_error {
            self.debug.set_error(message.clone());
        } else {
            self.debug.set_note(Some(message.clone()));
        }
        let notice_id = self.next_image_paste_id;
        self.next_image_paste_id = self.next_image_paste_id.wrapping_add(1).max(1);
        let ttl = if is_error {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(2)
        };
        let clear_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ttl).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .image_paste_notice
                    .as_ref()
                    .is_some_and(|n| n.id == notice_id)
                {
                    this.image_paste_notice = None;
                    cx.notify();
                }
            });
        });
        self.image_paste_notice = Some(ImagePasteNotice {
            id: notice_id,
            message,
            is_error,
            _clear_task: clear_task,
        });
        cx.notify();
    }

    pub(crate) fn dismiss_image_paste_notice(&mut self, cx: &mut Context<Self>) {
        if self.image_paste_notice.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn cancel_active_image_paste(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(active) = self.active_image_paste.take() else {
            return false;
        };
        active.cancel.cancel();
        cx.emit(TabUploadStateChangedEvent);
        self.set_image_paste_notice(format!("Canceled upload to {}", active.host), false, cx);
        true
    }

    pub(crate) fn start_remote_image_upload(
        &mut self,
        target: SshTarget,
        payload: ImagePastePayload,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev) = self.active_image_paste.take() {
            prev.cancel.cancel();
        }
        self.image_paste_notice = None;
        self.selection.clear();
        self.external_file_drag.finish();

        let upload_id = self.next_image_paste_id;
        self.next_image_paste_id = self.next_image_paste_id.wrapping_add(1).max(1);
        let host = target.display_host.clone();
        let ssh_pid = target.ssh_pid;
        let item_noun = upload_item_label(&payload);
        let cancel = Arc::new(UploadCancelToken::new());
        let (progress_tx, progress_rx) = async_channel::unbounded();

        let worker_target = target.clone();
        let worker_cancel = Arc::clone(&cancel);
        let worker_tx = progress_tx.clone();
        let spawn_result = std::thread::Builder::new()
            .name("agent-ssh-file-upload".to_string())
            .spawn(move || {
                let result =
                    upload_images_over_ssh(&worker_target, payload, &worker_cancel, &worker_tx);
                let _ = worker_tx.send_blocking(UploadProgressEvent::Finished(result));
            });

        if let Err(err) = spawn_result {
            self.set_image_paste_notice(format!("Failed to start upload thread: {err}"), true, cx);
            return;
        }

        let host_for_task = host.clone();
        let noun_for_task = item_noun.clone();
        let task = cx.spawn(async move |this, cx| {
            while let Ok(event) = progress_rx.recv().await {
                match event {
                    UploadProgressEvent::Progress {
                        current_index,
                        total_count,
                        sent_bytes,
                        total_bytes,
                    } => {
                        let status = format_upload_progress(
                            &host_for_task,
                            &noun_for_task,
                            current_index,
                            total_count,
                            sent_bytes,
                            total_bytes,
                        );
                        let keep_going = this
                            .update(cx, |this, cx| {
                                let Some(active) = this.active_image_paste.as_mut() else {
                                    return false;
                                };
                                if active.id != upload_id {
                                    return false;
                                }
                                active.status_text = status;
                                cx.notify();
                                true
                            })
                            .unwrap_or(false);
                        if !keep_going {
                            break;
                        }
                    }
                    UploadProgressEvent::Finished(result) => {
                        let _ = this.update(cx, |this, cx| {
                            if this
                                .active_image_paste
                                .as_ref()
                                .is_none_or(|a| a.id != upload_id)
                            {
                                return;
                            }
                            let Some(active) = this.active_image_paste.take() else {
                                return;
                            };
                            cx.emit(TabUploadStateChangedEvent);

                            match result {
                                Ok(remote_paths) => {
                                    let still_same_ssh = this
                                        .active_ssh_target()
                                        .is_some_and(|cur| cur.ssh_pid == active.ssh_pid);
                                    if still_same_ssh {
                                        let text = format_paths_for_paste(&remote_paths);
                                        if !text.is_empty() {
                                            this.input_mirror.insert_at_cursor(&text);
                                            this.write_paste_input(&text);
                                        }
                                        let count = remote_paths.len();
                                        let label = if count == 1 {
                                            noun_for_task.clone()
                                        } else {
                                            format!("{count} files")
                                        };
                                        this.set_image_paste_notice(
                                            format!("Pasted {label} to {}", active.host),
                                            false,
                                            cx,
                                        );
                                    } else {
                                        this.set_image_paste_notice(
                                            "SSH session ended; remote paste aborted",
                                            true,
                                            cx,
                                        );
                                    }
                                }
                                Err(UploadError::Canceled) => {
                                    cx.notify();
                                }
                                Err(UploadError::Failed(msg)) => {
                                    this.set_image_paste_notice(msg, true, cx);
                                }
                            }
                        });
                        break;
                    }
                }
            }
        });

        let initial_status = format!("Uploading {item_noun} to {host}...");
        self.debug.set_note(Some(initial_status.clone()));
        self.active_image_paste = Some(ActiveImagePaste {
            id: upload_id,
            host,
            status_text: initial_status,
            ssh_pid,
            cancel,
            _task: task,
        });
        cx.emit(TabUploadStateChangedEvent);
        cx.notify();
    }
}

fn upload_item_label(payload: &ImagePastePayload) -> String {
    match payload {
        ImagePastePayload::ClipboardBytes { .. } => "image".to_string(),
        ImagePastePayload::LocalFiles(paths) if paths.len() == 1 => paths[0]
            .file_name()
            .and_then(|n| n.to_str())
            .map(|name| {
                if name.chars().count() <= 24 {
                    name.to_string()
                } else {
                    let prefix: String = name.chars().take(21).collect();
                    format!("{prefix}...")
                }
            })
            .unwrap_or_else(|| "file".to_string()),
        ImagePastePayload::LocalFiles(paths) => format!("{} files", paths.len()),
    }
}

fn format_upload_progress(
    host: &str,
    item_label: &str,
    current_index: usize,
    total_count: usize,
    sent_bytes: usize,
    total_bytes: usize,
) -> String {
    let pct = if total_bytes > 0 {
        ((sent_bytes.min(total_bytes) as f64 / total_bytes as f64) * 100.0).round() as u32
    } else {
        0
    };
    let size_part = format!(
        "{pct}% · {} / {}",
        format_byte_size(sent_bytes),
        format_byte_size(total_bytes)
    );
    if total_count > 1 {
        format!("Uploading {current_index}/{total_count} to {host} ({size_part})")
    } else {
        format!("Uploading {item_label} to {host} ({size_part})")
    }
}

impl EventEmitter<TerminalExitedEvent> for AgentTerminal {}
impl EventEmitter<TabUploadStateChangedEvent> for AgentTerminal {}

impl Drop for AgentTerminal {
    fn drop(&mut self) {
        if let Some(active) = self.active_image_paste.take() {
            active.cancel.cancel();
        }
        if let Some(child) = &self.child {
            let mut child = child.lock();
            let _ = child.kill();
            // kill 之后必须 wait：否则子进程以僵尸形式挂在进程表里直到 app 退出。
            // 反复开关 tab 会一个个攒起来。
            let _ = child.wait();
        }
    }
}

pub(crate) fn compute_grid_size(
    viewport: gpui::Size<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    show_status_bar: bool,
) -> GridSize {
    let mut usable_width = viewport.width - (TEXT_PADDING_X * 2.0);
    let status_height = if show_status_bar {
        STATUS_BAR_HEIGHT
    } else {
        px(0.0)
    };
    let mut usable_height =
        viewport.height - CUSTOM_TITLE_BAR_HEIGHT - status_height - (TEXT_PADDING_Y * 2.0);

    if usable_width < cell_width {
        usable_width = cell_width;
    }
    if usable_height < line_height {
        usable_height = line_height;
    }

    let cols = ((usable_width / cell_width).floor() as u32).max(MIN_COLS as u32) as u16;
    let rows = ((usable_height / line_height).floor() as u32).max(MIN_ROWS as u32) as u16;

    GridSize { cols, rows }
}

pub(crate) fn snapshot_to_lines(snapshot: &ScreenSnapshot) -> Vec<String> {
    snapshot
        .cells
        .iter()
        .map(|row| {
            let mut line = row_text_without_wide_spacers(row);
            while line.ends_with(' ') {
                line.pop();
            }
            line
        })
        .collect()
}

enum SixelPending {
    Sixel(Vec<u8>),
    TmuxPassthrough { payload: Vec<u8>, raw: Vec<u8> },
}

/// 单遍构建一行 `RowSnapshot`：同步统计 `has_colon` / `has_links` / `has_expands_layout`，
/// 99% 无 `:` 的行零额外扫描与零 URL 堆分配。
fn snapshot_grid_row(
    grid_row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>,
    cols: usize,
    lut: &ColorLut,
    forced_double_width_chars: &HashSet<char>,
    generation: u64,
    url_scan_scratch: Option<&mut String>,
) -> Arc<RowSnapshot> {
    let default_fg = lut.default_fg();
    let mut cells = Vec::with_capacity(cols);
    let mut has_colon = false;
    let mut has_links = false;
    let mut has_expands = false;

    for col in 0..cols {
        let snap = snapshot_cell_with_lut(&grid_row[Column(col)], lut, forced_double_width_chars)
            .unwrap_or_else(|| blank_cell(default_fg));
        has_colon |= snap.ch == ':';
        has_links |= snap.link().is_some();
        has_expands |= snap.expands_layout();
        cells.push(snap);
    }
    if has_colon && let Some(scratch) = url_scan_scratch {
        has_links |= annotate_plain_text_links_for_row(&mut cells, scratch);
    }
    Arc::new(RowSnapshot::from_parts(
        generation,
        cells,
        has_links,
        has_expands,
    ))
}

fn annotate_plain_text_links_for_row(row: &mut [CellSnapshot], scratch: &mut String) -> bool {
    scratch.clear();
    push_row_text_without_wide_spacers(row, scratch);
    if find_next_url_scheme(scratch).is_none() {
        return false;
    }

    let mut char_cols = Vec::with_capacity(row.len());
    let mut col = 0usize;
    while col < row.len() {
        let cell = &row[col];
        char_cols.extend(std::iter::repeat_n(col, 1 + cell.zerowidth().len()));
        col = col.saturating_add(cell_advance_cols(cell));
    }

    let mut annotated = false;
    for (start, end, uri) in find_plain_text_links(scratch) {
        let uri: Arc<str> = Arc::from(uri);
        let end = end.min(char_cols.len());
        for &cell_col in &char_cols[start.min(end)..end] {
            annotated |= row[cell_col].set_link_if_none(&uri);
        }
    }
    annotated
}

fn find_plain_text_links(text: &str) -> Vec<(usize, usize, String)> {
    let mut links = Vec::new();
    let mut search_start = 0usize;
    let mut char_offset = 0usize;
    while let Some((scheme_start, scheme_len)) = find_next_url_scheme(&text[search_start..]) {
        let start = search_start + scheme_start;
        char_offset += text[search_start..start].chars().count();
        let body_start = start + scheme_len;
        let raw_end = text[body_start..]
            .find(|ch: char| {
                ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '"' | '\'')
            })
            .map_or(text.len(), |rel| body_start + rel);
        let trimmed =
            text[start..raw_end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        let end = start + trimmed.len();
        let next_search = end.max(body_start);
        if end > body_start {
            let end_col = char_offset + trimmed.chars().count();
            links.push((char_offset, end_col, trimmed.to_string()));
        }
        char_offset += text[start..next_search].chars().count();
        search_start = next_search;
    }
    links
}

/// 单遍扫描 `"://"` 并回看前缀，替代此前对每行做 3 遍 `str::find`。
fn find_next_url_scheme(text: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    while let Some(rel) = text[offset..].find("://") {
        let colon = offset + rel;
        for scheme in ["https", "http", "file"] {
            if text[..colon].ends_with(scheme) {
                return Some((colon - scheme.len(), scheme.len() + 3));
            }
        }
        offset = colon + 3;
    }
    None
}

fn parse_font_fallbacks(raw: &[String]) -> Option<FontFallbacks> {
    let fallbacks = font_fallback_families(raw);
    (!fallbacks.is_empty()).then(|| FontFallbacks::from_fonts(fallbacks))
}

fn parse_double_width_chars(raw: &[String]) -> HashSet<char> {
    raw.iter()
        .flat_map(|entry| entry.chars())
        .filter(|ch| !ch.is_whitespace())
        .collect()
}

pub(crate) fn run_self_check() -> Result<()> {
    for (spec, expected) in [
        ("enter", b"\r".as_slice()),
        ("alt-x", b"\x1bx".as_slice()),
        ("ctrl-c", b"\x03".as_slice()),
    ] {
        let ks = gpui::Keystroke::parse(spec).with_context(|| format!("parse {spec}"))?;
        ensure!(
            encode_keystroke(&ks).as_deref() == Some(expected),
            "{spec} keystroke encoding mismatch"
        );
    }

    let make_ks = |key: &str, key_char: Option<&str>, platform: bool| gpui::Keystroke {
        modifiers: gpui::Modifiers {
            platform,
            ..gpui::Modifiers::none()
        },
        key: key.to_string(),
        key_char: key_char.map(str::to_string),
    };
    ensure!(
        encode_keystroke(&make_ks("x", Some("你"), false)) == Some("你".as_bytes().to_vec()),
        "chinese ime keystroke encoding mismatch"
    );
    ensure!(
        encode_keystroke(&make_ks("a", None, false)).is_none(),
        "ime in-progress keystroke should not emit bytes"
    );
    ensure!(
        encode_keystroke(&make_ks("v", Some("v"), true)).is_none(),
        "cmd-v should not be forwarded as raw character"
    );

    let default_colors = alacritty_terminal::term::color::Colors::default();
    ensure!(
        indexed_to_rgb(16, &default_colors) == (0, 0, 0),
        "indexed color 16 mismatch"
    );
    ensure!(
        indexed_to_rgb(231, &default_colors) == (255, 255, 255),
        "indexed color 231 mismatch"
    );

    let grid = compute_grid_size(
        gpui::size(gpui::px(1000.0), gpui::px(520.0)),
        gpui::px(8.0),
        line_height_for(DEFAULT_FONT_SIZE),
        false,
    );
    ensure!(
        grid.cols >= 80,
        "computed columns too small for 1000px viewport"
    );
    ensure!(
        grid.rows >= 20,
        "computed rows too small for 520px viewport"
    );

    println!(
        "self-check passed: keyboard/color/grid invariants OK (cols={}, rows={})",
        grid.cols, grid.rows
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{recording_writer, wait_for_recorded_bytes};
    use alacritty_terminal::term::Osc52;

    fn make_test_term(
        config: Config,
        writer: Option<PtyWriteHandle>,
    ) -> (
        Term<TitleTrackingListener>,
        Processor<StdSyncHandler>,
        Arc<Mutex<Vec<PendingTerminalEvent>>>,
    ) {
        let pending_events = Arc::new(Mutex::new(Vec::new()));
        let term = Term::new(
            config,
            &GridSize { cols: 80, rows: 24 },
            TitleTrackingListener {
                title: Arc::new(Mutex::new(None)),
                writer,
                pending_events: pending_events.clone(),
                has_images: Arc::new(AtomicBool::new(false)),
            },
        );
        (term, Processor::<StdSyncHandler>::new(), pending_events)
    }

    #[test]
    fn device_status_report_writes_cursor_position_to_pty() {
        let (writer, bytes) = recording_writer();
        let (mut term, mut processor, _) =
            make_test_term(Config::default(), Some(PtyWriteHandle::spawn(writer)));

        processor.advance(&mut term, b"abc");
        processor.advance(&mut term, b"\x1b[6n");

        wait_for_recorded_bytes(&bytes, b"\x1b[1;4R");
    }

    #[test]
    fn osc52_copy_sequence_is_queued_for_clipboard_store() {
        let (mut term, mut processor, pending_events) = make_test_term(Config::default(), None);

        processor.advance(&mut term, b"\x1b]52;c;SGVsbG8=\x07");

        let events = pending_events.lock().clone();
        assert_eq!(events.len(), 1);
        match &events[0] {
            PendingTerminalEvent::ClipboardStore(ClipboardType::Clipboard, text) => {
                assert_eq!(text, "Hello");
            }
            _ => panic!("expected clipboard store event"),
        }
    }

    #[test]
    fn osc52_paste_query_is_queued_for_clipboard_load() {
        let config = Config {
            osc52: Osc52::CopyPaste,
            ..Config::default()
        };
        let (mut term, mut processor, pending_events) = make_test_term(config, None);

        processor.advance(&mut term, b"\x1b]52;c;?\x07");

        let events = pending_events.lock().clone();
        assert_eq!(events.len(), 1);
        match &events[0] {
            PendingTerminalEvent::ClipboardLoad(ClipboardType::Clipboard, _) => {}
            _ => panic!("expected clipboard load event"),
        }
    }

    #[test]
    fn kitty_keyboard_query_is_ignored_when_terminal_config_disables_protocol() {
        let (writer, bytes) = recording_writer();
        let (mut term, mut processor, _) =
            make_test_term(Config::default(), Some(PtyWriteHandle::spawn(writer)));

        processor.advance(&mut term, b"\x1b[?u");

        // 反向断言：给写线程一点时间，确认确实什么都没写出去。
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(bytes.lock().is_empty());
        assert!(!term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
    }

    fn make_kitty_term(
        writer: Option<PtyWriteHandle>,
    ) -> (Term<TitleTrackingListener>, Processor<StdSyncHandler>) {
        let (term, proc, _) = make_test_term(
            Config {
                kitty_keyboard: true,
                ..Config::default()
            },
            writer,
        );
        (term, proc)
    }

    #[test]
    fn kitty_keyboard_runtime_push_enables_mode_when_app_config_allows_protocol() {
        let (mut term, mut processor) = make_kitty_term(None);
        processor.advance(&mut term, b"\x1b[>1u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    }

    #[test]
    fn kitty_keyboard_set_mode_updates_active_mode_when_enabled() {
        let (mut term, mut processor) = make_kitty_term(None);
        processor.advance(&mut term, b"\x1b[=1;1u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    }

    #[test]
    fn kitty_keyboard_query_reports_pushed_mode_when_enabled() {
        let (writer, bytes) = recording_writer();
        let (mut term, mut processor) = make_kitty_term(Some(PtyWriteHandle::spawn(writer)));
        processor.advance(&mut term, b"\x1b[>1u");
        processor.advance(&mut term, b"\x1b[?u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        wait_for_recorded_bytes(&bytes, b"\x1b[?1u");
    }

    #[test]
    fn kitty_keyboard_push_and_pop_modes_when_enabled() {
        let (mut term, mut processor) = make_kitty_term(None);
        processor.advance(&mut term, b"\x1b[>1u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(!term.mode().contains(TermMode::REPORT_EVENT_TYPES));

        processor.advance(&mut term, b"\x1b[>3u");
        assert!(
            term.mode()
                .contains(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_EVENT_TYPES)
        );

        processor.advance(&mut term, b"\x1b[<u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert!(!term.mode().contains(TermMode::REPORT_EVENT_TYPES));

        processor.advance(&mut term, b"\x1b[<u");
        assert!(!term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
    }

    #[test]
    fn plain_text_link_detection_trims_trailing_punctuation() {
        let links = find_plain_text_links("open https://example.com/path?q=1). next");
        assert_eq!(
            links,
            vec![(5, 33, "https://example.com/path?q=1".to_string())]
        );
    }

    #[test]
    fn plain_text_link_annotation_preserves_osc8_links() {
        let mut row: Vec<CellSnapshot> = "go https://fallback.test"
            .chars()
            .map(CellSnapshot::with_char)
            .collect();
        let osc8: Arc<str> = Arc::from("https://osc8.test");
        row[3].set_link_if_none(&osc8);

        let mut scratch = String::new();
        annotate_plain_text_links_for_row(&mut row, &mut scratch);

        assert_eq!(row[3].link(), Some("https://osc8.test"));
        assert_eq!(row[4].link(), Some("https://fallback.test"));
    }

    #[test]
    fn snapshot_to_lines_preserves_cell_zerowidth_sequence() {
        let snapshot = ScreenSnapshot {
            cells: vec![Arc::new(RowSnapshot::from_cells(
                1,
                vec![
                    CellSnapshot::with_char('\u{1f4c1}').with_zerowidth(vec!['\u{fe0f}']),
                    CellSnapshot::with_char(' '),
                ],
            ))],
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            alt_screen: false,
        };

        assert_eq!(snapshot_to_lines(&snapshot), vec!["\u{1f4c1}\u{fe0f}"]);
    }

    #[test]
    fn font_fallbacks_keep_user_fonts_first_and_deduped() {
        let fallbacks = parse_font_fallbacks(&[
            "Custom Symbols".to_string(),
            "Apple Color Emoji".to_string(),
            "custom symbols".to_string(),
        ])
        .expect("fallbacks");
        let fallback_list = fallbacks.fallback_list();

        assert_eq!(
            fallback_list.first().map(String::as_str),
            Some("Custom Symbols")
        );
        assert_eq!(
            fallback_list.get(1).map(String::as_str),
            Some("Apple Color Emoji")
        );
        assert_eq!(
            fallback_list
                .iter()
                .filter(|font| font.eq_ignore_ascii_case("Custom Symbols"))
                .count(),
            1
        );
    }
}
