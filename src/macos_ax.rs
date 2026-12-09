#[cfg(target_os = "macos")]
use cocoa::{
    base::{YES, id, nil},
    foundation::{NSRange, NSString, NSUInteger},
};
#[cfg(target_os = "macos")]
use objc::{msg_send, sel, sel_impl};
#[cfg(target_os = "macos")]
use raw_window_handle::RawWindowHandle;
#[cfg(target_os = "macos")]
use std::{borrow::Cow, ffi::CStr, os::raw::c_char};

use gpui::Window;

use crate::text_utils::{should_accept_ax_override, should_publish_model_to_ax};

#[derive(Clone, Debug)]
pub(crate) struct NativeAxInputState {
    pub(crate) text: String,
    pub(crate) cursor_utf16: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NativeAxSyncResult {
    pub(crate) override_from_ax: Option<NativeAxInputState>,
    pub(crate) published_model: bool,
}

#[cfg(target_os = "macos")]
pub(crate) fn appkit_ns_view(window: &Window) -> Option<id> {
    let window_handle = raw_window_handle::HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = window_handle.as_raw() else {
        return None;
    };
    let ns_view = handle.ns_view.as_ptr() as id;
    (ns_view != nil).then_some(ns_view)
}

#[cfg(target_os = "macos")]
pub(crate) unsafe fn autoreleased_nsstring(value: &str) -> id {
    unsafe {
        let string = NSString::alloc(nil).init_str(value);
        msg_send![string, autorelease]
    }
}

#[cfg(target_os = "macos")]
unsafe fn nsstring_as_cow<'a>(value: id) -> Cow<'a, str> {
    if value == nil {
        return Cow::Borrowed("");
    }
    let utf8: *const c_char = unsafe { msg_send![value, UTF8String] };
    if utf8.is_null() {
        return Cow::Borrowed("");
    }
    unsafe { CStr::from_ptr(utf8) }.to_string_lossy()
}

#[cfg(target_os = "macos")]
pub(crate) fn sync_native_ax_input_view(
    window: &Window,
    initialized_view: &mut Option<usize>,
    input_line: &str,
    cursor_utf16: usize,
    last_published_line: &str,
    last_published_cursor_utf16: usize,
    allow_ax_override: bool,
) -> NativeAxSyncResult {
    let Some(ns_view) = appkit_ns_view(window) else {
        return NativeAxSyncResult::default();
    };
    let mut result = NativeAxSyncResult::default();

    unsafe {
        // Keep the focused native view itself text-readable for tools like voice-correct,
        // which query AXFocusedUIElement -> AXValue/AXSelectedTextRange.
        // 4 个静态 AX 属性只对该 ns_view 初始化一次，避免每 100ms 反复分配 NSString 并触发 AppKit 通知。
        let view_addr = ns_view as usize;
        if *initialized_view != Some(view_addr) {
            let text_role = autoreleased_nsstring("AXTextField");
            let text_label = autoreleased_nsstring("Terminal Input Line");
            let identifier = autoreleased_nsstring("agent-terminal-input-line");
            let _: () = msg_send![ns_view, setAccessibilityElement: YES];
            let _: () = msg_send![ns_view, setAccessibilityRole: text_role];
            let _: () = msg_send![ns_view, setAccessibilityLabel: text_label];
            let _: () = msg_send![ns_view, setAccessibilityIdentifier: identifier];
            *initialized_view = Some(view_addr);
        }

        let current_value: id = msg_send![ns_view, accessibilityValue];
        let current_text = nsstring_as_cow(current_value);
        let current_range: NSRange = msg_send![ns_view, accessibilitySelectedTextRange];
        let current_cursor_utf16 =
            (current_range.location as usize).saturating_add(current_range.length as usize);
        let current_cursor_utf16 = if current_text.as_ref() == input_line {
            current_cursor_utf16.min(input_line.encode_utf16().count())
        } else {
            current_cursor_utf16.min(current_text.encode_utf16().count())
        };

        let accepting_ax_override = allow_ax_override
            && should_accept_ax_override(
                &current_text,
                current_cursor_utf16,
                input_line,
                cursor_utf16,
                last_published_line,
                last_published_cursor_utf16,
            );
        let publishing_model = should_publish_model_to_ax(
            &current_text,
            current_cursor_utf16,
            input_line,
            cursor_utf16,
            accepting_ax_override,
        );

        if accepting_ax_override {
            result.override_from_ax = Some(NativeAxInputState {
                text: current_text.into_owned(),
                cursor_utf16: current_cursor_utf16,
            });
        }

        if publishing_model {
            let value = autoreleased_nsstring(input_line);
            let cursor_range = NSRange {
                location: cursor_utf16 as NSUInteger,
                length: 0,
            };
            let _: () = msg_send![ns_view, setAccessibilityValue: value];
            let _: () = msg_send![ns_view, setAccessibilitySelectedTextRange: cursor_range];
            result.published_model = true;
        }
    }

    result
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn sync_native_ax_input_view(
    _window: &Window,
    _initialized_view: &mut Option<usize>,
    _input_line: &str,
    _cursor_utf16: usize,
    _last_published_line: &str,
    _last_published_cursor_utf16: usize,
    _allow_ax_override: bool,
) -> NativeAxSyncResult {
    NativeAxSyncResult::default()
}
