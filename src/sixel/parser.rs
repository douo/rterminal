//! Splits the PTY byte stream into SIXEL / tmux-passthrough DCS payloads and
//! plain terminal bytes.
//!
//! The parser is deliberately transparent: anything that is not a DCS sequence
//! (CSI, OSC, plain text, …) is re-emitted byte-for-byte as [`SixelStreamAction::Bytes`]
//! so the downstream `alacritty_terminal` processor still sees an unmodified stream.

/// 单个未终止 DCS 能吃进来的字节上限。
///
/// 没有上限时 `printf '\x1bP'; cat 大文件` 会让整个会话的后续输出全部被吞进
/// `payload` + `raw` 两个 Vec（双份缓冲）：屏幕停止更新、内存无界增长，而且没有
/// 任何恢复手段。纯 ASCII 文本永远不含 0x9c，所以这不是理论问题。
///
/// 超限后我们放弃自己解析，把已经吃进来的字节原样交给下游的 alacritty VTE。
/// 那才是正统的 DCS 实现：它对未知 DCS 只是丢弃 put()，不会无界缓冲，
/// 而且如果流里后面真出现了 ST，它能自己退出 DCS 状态。
const MAX_DCS_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct SixelStreamParser {
    state: SixelStreamState,
    max_dcs_bytes: usize,
}

impl Default for SixelStreamParser {
    fn default() -> Self {
        Self {
            state: SixelStreamState::Ground,
            max_dcs_bytes: MAX_DCS_BYTES,
        }
    }
}

/// CAN / SUB：ECMA-48 规定它们中止当前控制序列。
#[inline]
fn aborts_control_sequence(byte: u8) -> bool {
    byte == 0x18 || byte == 0x1a
}

pub(crate) enum SixelStreamActionRef<'a> {
    Bytes(&'a [u8]),
    Sixel(Vec<u8>),
    TmuxPassthrough { payload: Vec<u8>, raw: Vec<u8> },
    UnknownDcs(Vec<u8>),
}

#[cfg(test)]
pub(crate) enum SixelStreamAction {
    Bytes(Vec<u8>),
    Sixel(Vec<u8>),
    TmuxPassthrough { payload: Vec<u8> },
    UnknownDcs(Vec<u8>),
}

struct DcsData {
    action: u8,
    raw: Vec<u8>,
    payload: Vec<u8>,
    pending_escape: bool,
    /// 还差几个 UTF-8 连续字节没读完。裸 0x9c（C1 ST）只有在**不是**连续字节
    /// 时才是终止符（DSP-12）：SIXEL 载荷是纯 ASCII 不受影响，但含 UTF-8 的
    /// 未知 DCS / tmux passthrough 里，多字节字符的第二字节完全可能是 0x9c
    ///（如 U+011C 'Ĝ' = C4 9C），按终止符处理会把序列拦腰截断。
    utf8_continuations: u8,
}

#[derive(Default)]
enum SixelStreamState {
    #[default]
    Ground,
    Escape,
    DcsEntry(Vec<u8>),
    DcsData(Box<DcsData>),
}

/// 该字节作为 UTF-8 首字节时后面跟几个连续字节（非首字节返回 0）。
#[inline]
fn utf8_continuation_len(byte: u8) -> u8 {
    match byte {
        0xc2..=0xdf => 1,
        0xe0..=0xef => 2,
        0xf0..=0xf4 => 3,
        _ => 0,
    }
}

#[inline]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    unsafe extern "C" {
        fn memchr(
            s: *const std::ffi::c_void,
            c: std::ffi::c_int,
            n: usize,
        ) -> *const std::ffi::c_void;
    }
    let ptr = unsafe { memchr(haystack.as_ptr().cast(), i32::from(needle), haystack.len()) };
    (!ptr.is_null()).then(|| ptr as usize - haystack.as_ptr() as usize)
}

impl SixelStreamParser {
    fn take_dcs_data(&mut self) -> Box<DcsData> {
        match std::mem::take(&mut self.state) {
            SixelStreamState::DcsData(data) => data,
            _ => unreachable!(),
        }
    }

    /// 零拷贝切片分发：在 `Ground` 态用 `memchr` 直接扫描 DCS 起始符 `ESC P`，
    /// 对普通文本与海量 CSI/OSC 彩色输出整块零拷贝透传，吞吐接近内存带宽。
    pub(crate) fn advance_with(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(SixelStreamActionRef<'_>),
    ) {
        let mut cursor = 0usize;
        let mut plain_start = 0usize;

        while cursor < bytes.len() {
            match &mut self.state {
                SixelStreamState::Ground => {
                    let mut scan = cursor + 1;
                    let mut dcs_esc = None;
                    while scan < bytes.len() {
                        let Some(rel) = find_byte(&bytes[scan..], b'P') else {
                            break;
                        };
                        let p_pos = scan + rel;
                        if bytes[p_pos - 1] == 0x1b {
                            dcs_esc = Some(p_pos - 1);
                            break;
                        }
                        scan = p_pos + 1;
                    }
                    if let Some(esc_pos) = dcs_esc {
                        if plain_start < esc_pos {
                            emit(SixelStreamActionRef::Bytes(&bytes[plain_start..esc_pos]));
                        }
                        self.state = SixelStreamState::DcsEntry(vec![0x1b, b'P']);
                        cursor = esc_pos + 2;
                        plain_start = cursor;
                    } else if bytes.last() == Some(&0x1b) {
                        let end = bytes.len() - 1;
                        if plain_start < end {
                            emit(SixelStreamActionRef::Bytes(&bytes[plain_start..end]));
                        }
                        self.state = SixelStreamState::Escape;
                        cursor = bytes.len();
                        plain_start = cursor;
                    } else {
                        cursor = bytes.len();
                        break;
                    }
                }
                SixelStreamState::Escape => {
                    let byte = bytes[cursor];
                    cursor += 1;
                    plain_start = cursor;
                    match byte {
                        b'P' => self.state = SixelStreamState::DcsEntry(vec![0x1b, b'P']),
                        0x1b => emit(SixelStreamActionRef::Bytes(&[0x1b])),
                        other => {
                            let pair = [0x1b, other];
                            emit(SixelStreamActionRef::Bytes(&pair));
                            self.state = SixelStreamState::Ground;
                        }
                    }
                }
                SixelStreamState::DcsEntry(raw) => {
                    let byte = bytes[cursor];
                    cursor += 1;
                    plain_start = cursor;
                    raw.push(byte);
                    if aborts_control_sequence(byte) || raw.len() > self.max_dcs_bytes {
                        let abandoned = match std::mem::take(&mut self.state) {
                            SixelStreamState::DcsEntry(r) => r,
                            _ => unreachable!(),
                        };
                        emit(SixelStreamActionRef::Bytes(&abandoned));
                    } else if (0x40..=0x7e).contains(&byte) {
                        let raw = match std::mem::take(&mut self.state) {
                            SixelStreamState::DcsEntry(r) => r,
                            _ => unreachable!(),
                        };
                        self.state = SixelStreamState::DcsData(Box::new(DcsData {
                            action: byte,
                            raw,
                            payload: Vec::new(),
                            pending_escape: false,
                            utf8_continuations: 0,
                        }));
                    }
                }
                SixelStreamState::DcsData(data) => {
                    // 批量吞入纯 ASCII 普通 DCS 载荷（例如大段 SIXEL 像素数据），避免逐字节分发。
                    if !data.pending_escape && data.utf8_continuations == 0 {
                        let remaining = &bytes[cursor..];
                        let budget = self.max_dcs_bytes.saturating_sub(data.raw.len());
                        let scan_len = remaining.len().min(budget);
                        let run_len = remaining[..scan_len]
                            .iter()
                            .position(|&b| b == 0x1b || b == 0x18 || b == 0x1a || b >= 0x80)
                            .unwrap_or(scan_len);
                        if run_len > 0 {
                            let slice = &remaining[..run_len];
                            data.raw.extend_from_slice(slice);
                            data.payload.extend_from_slice(slice);
                            cursor += run_len;
                            plain_start = cursor;
                            continue;
                        }
                    }

                    let byte = bytes[cursor];
                    cursor += 1;
                    plain_start = cursor;

                    data.raw.push(byte);
                    let inside_utf8_char = data.utf8_continuations > 0;
                    if inside_utf8_char {
                        data.utf8_continuations -= 1;
                    } else {
                        data.utf8_continuations = utf8_continuation_len(byte);
                    }

                    if aborts_control_sequence(byte) || data.raw.len() > self.max_dcs_bytes {
                        let data = self.take_dcs_data();
                        emit(SixelStreamActionRef::Bytes(&data.raw));
                    } else if byte == 0x9c && !inside_utf8_char {
                        let data = self.take_dcs_data();
                        emit(finish_dcs(*data));
                    } else if data.pending_escape {
                        if data.action == b't' && byte == 0x1b {
                            data.payload.extend_from_slice(&[0x1b, byte]);
                            data.pending_escape = false;
                        } else if byte == b'\\' {
                            let data = self.take_dcs_data();
                            emit(finish_dcs(*data));
                        } else {
                            data.payload.extend_from_slice(&[0x1b, byte]);
                            data.pending_escape = byte == 0x1b;
                        }
                    } else if byte == 0x1b {
                        data.pending_escape = true;
                    } else {
                        data.payload.push(byte);
                    }
                }
            }
        }

        if matches!(self.state, SixelStreamState::Ground) && plain_start < cursor {
            emit(SixelStreamActionRef::Bytes(&bytes[plain_start..cursor]));
        }
    }

    #[cfg(test)]
    pub(crate) fn advance(&mut self, bytes: &[u8]) -> Vec<SixelStreamAction> {
        let mut actions = Vec::new();
        self.advance_with(bytes, |action| match action {
            SixelStreamActionRef::Bytes(slice) => {
                if let Some(SixelStreamAction::Bytes(prev)) = actions.last_mut() {
                    prev.extend_from_slice(slice);
                } else {
                    actions.push(SixelStreamAction::Bytes(slice.to_vec()));
                }
            }
            SixelStreamActionRef::Sixel(payload) => actions.push(SixelStreamAction::Sixel(payload)),
            SixelStreamActionRef::TmuxPassthrough { payload, .. } => {
                actions.push(SixelStreamAction::TmuxPassthrough { payload });
            }
            SixelStreamActionRef::UnknownDcs(raw) => {
                actions.push(SixelStreamAction::UnknownDcs(raw));
            }
        });
        actions
    }

    #[cfg(test)]
    fn with_max_dcs_bytes(max_dcs_bytes: usize) -> Self {
        Self {
            state: SixelStreamState::Ground,
            max_dcs_bytes,
        }
    }
}

fn finish_dcs<'a>(data: DcsData) -> SixelStreamActionRef<'a> {
    match data.action {
        b'q' => SixelStreamActionRef::Sixel(data.payload),
        b't' => SixelStreamActionRef::TmuxPassthrough {
            payload: data.payload,
            raw: data.raw,
        },
        _ => SixelStreamActionRef::UnknownDcs(data.raw),
    }
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::sixel::decode_tmux_passthrough_sixel;

    use super::{SixelStreamAction, SixelStreamParser};

    #[test]
    fn sixel_stream_parser_extracts_sixel_and_preserves_text() {
        let mut parser = SixelStreamParser::default();
        let actions = parser.advance(b"before\x1bPq~\x1b\\after");

        assert_eq!(actions.len(), 3);
        match &actions[0] {
            SixelStreamAction::Bytes(bytes) => assert_eq!(bytes, b"before"),
            _ => panic!("expected leading text"),
        }
        match &actions[1] {
            SixelStreamAction::Sixel(payload) => assert_eq!(payload, b"~"),
            _ => panic!("expected sixel payload"),
        }
        match &actions[2] {
            SixelStreamAction::Bytes(bytes) => assert_eq!(bytes, b"after"),
            _ => panic!("expected trailing text"),
        }
    }

    /// 回归：未终止的 DCS 曾经会把整个会话的输出吞进内部缓冲，屏幕永久停止更新。
    /// 现在超过上限就放弃解析、原样吐回字节，并且解析器回到 Ground——
    /// 所以后面一个合法的 SIXEL 仍然能被识别。
    #[test]
    fn sixel_stream_parser_abandons_unterminated_dcs_past_limit() {
        let mut parser = SixelStreamParser::with_max_dcs_bytes(64);
        let flood = vec![b'A'; 512];

        let mut passed_through = Vec::new();
        for action in parser.advance(b"\x1bPq") {
            if let SixelStreamAction::Bytes(bytes) = action {
                passed_through.extend_from_slice(&bytes);
            }
        }
        for action in parser.advance(&flood) {
            match action {
                SixelStreamAction::Bytes(bytes) => passed_through.extend_from_slice(&bytes),
                SixelStreamAction::Sixel(_) => panic!("unterminated DCS must not yield a sixel"),
                _ => {}
            }
        }

        // 吃进去的字节没有被吞掉，而是原样交给了下游。
        assert!(passed_through.starts_with(b"\x1bPq"));
        assert_eq!(passed_through.len(), 3 + flood.len());

        // 解析器已回到 Ground：后续合法 sixel 仍可识别。
        let actions = parser.advance(b"\x1bPq~\x1b\\");
        assert!(actions.iter().any(|action| matches!(
            action,
            SixelStreamAction::Sixel(payload) if payload == b"~"
        )));
    }

    #[test]
    fn sixel_stream_parser_treats_can_and_sub_as_dcs_abort() {
        for abort in [0x18u8, 0x1a] {
            let mut parser = SixelStreamParser::default();
            let mut input = Vec::from(b"\x1bPq~".as_slice());
            input.push(abort);
            input.extend_from_slice(b"after");

            let actions = parser.advance(&input);

            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, SixelStreamAction::Sixel(_))),
                "aborted DCS must not produce a sixel (abort byte {abort:#04x})"
            );

            let mut bytes = Vec::new();
            for action in &actions {
                if let SixelStreamAction::Bytes(chunk) = action {
                    bytes.extend_from_slice(chunk);
                }
            }
            // 中止字节本身也原样透传，让下游 VTE 自己处理中止语义。
            assert_eq!(bytes, input);
        }
    }

    /// 回归（DSP-12）：UTF-8 连续字节里的 0x9c 不是 ST。
    /// 'Ĝ'（U+011C）编码为 C4 9C——按裸终止符处理会把含 UTF-8 的 DCS 拦腰截断。
    #[test]
    fn sixel_stream_parser_ignores_9c_inside_utf8_sequences() {
        let mut parser = SixelStreamParser::default();
        let mut input = Vec::from(b"\x1bPx".as_slice());
        input.extend_from_slice("aĜb".as_bytes());
        input.extend_from_slice(b"\x1b\\");

        let actions = parser.advance(&input);

        assert_eq!(actions.len(), 1);
        match &actions[0] {
            SixelStreamAction::UnknownDcs(raw) => {
                assert_eq!(raw, &input, "DCS 应完整走到 ESC \\ 终止，而不是被 9C 截断");
            }
            _ => panic!("expected a single unknown DCS action"),
        }

        // 真正的裸 0x9c（不在 UTF-8 序列内）仍然是有效终止符。
        let mut parser = SixelStreamParser::default();
        let actions = parser.advance(b"\x1bPq~\x9cafter");
        assert!(actions.iter().any(|action| matches!(
            action,
            SixelStreamAction::Sixel(payload) if payload == b"~"
        )));
    }

    #[test]
    fn sixel_stream_parser_keeps_tmux_escaped_st_until_outer_terminator() {
        let mut parser = SixelStreamParser::default();
        let actions = parser.advance(b"before\x1bPtmux;\x1b\x1bPq~\x1b\x1b\\\x1b\\after");

        assert_eq!(actions.len(), 3);
        match &actions[0] {
            SixelStreamAction::Bytes(bytes) => assert_eq!(bytes, b"before"),
            _ => panic!("expected leading text"),
        }
        match &actions[1] {
            SixelStreamAction::TmuxPassthrough { payload, .. } => {
                assert_eq!(payload, b"mux;\x1b\x1bPq~\x1b\x1b\\");
                assert!(decode_tmux_passthrough_sixel(0, 0, payload).is_some());
            }
            _ => panic!("expected tmux passthrough payload"),
        }
        match &actions[2] {
            SixelStreamAction::Bytes(bytes) => assert_eq!(bytes, b"after"),
            _ => panic!("expected trailing text"),
        }
    }

    #[test]
    fn sixel_stream_parser_handles_split_esc_p_and_double_esc_and_plain_p() {
        // ESC 与 'P' 跨 chunk 切分，以及普通 'P' / 连续 ESC ESC P 边界。
        let mut parser = SixelStreamParser::default();
        let mut actions = parser.advance(b"PRINT \x1b[32mhi\x1b");
        actions.extend(parser.advance(b"Pq~\x1b\\mid\x1b\x1bPq!\x1b\\tail\x1b"));
        actions.extend(parser.advance(b"X"));

        let mut plain = Vec::new();
        let mut sixels = Vec::new();
        for action in actions {
            match action {
                SixelStreamAction::Bytes(b) => plain.extend_from_slice(&b),
                SixelStreamAction::Sixel(p) => sixels.push(p),
                _ => panic!("unexpected action"),
            }
        }
        assert_eq!(plain, b"PRINT \x1b[32mhimid\x1btail\x1bX");
        assert_eq!(sixels, vec![b"~".to_vec(), b"!".to_vec()]);
    }
}
