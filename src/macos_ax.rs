#[cfg(target_os = "macos")]
use cocoa::{
    base::{YES, id, nil},
    foundation::{NSRange, NSString, NSUInteger},
};
#[cfg(target_os = "macos")]
use objc::{class, msg_send, sel, sel_impl};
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
unsafe fn install_titlebar_drag_overrides_for_view(ns_view: id) {
    use cocoa::foundation::NSRect;
    use objc::runtime::{
        BOOL, Class, Imp, Method, NO, Object, Sel, class_addMethod, class_getInstanceMethod,
        object_getClass,
    };

    unsafe extern "C" {
        fn method_getTypeEncoding(method: *const Method) -> *const c_char;
    }

    extern "C" fn mouse_down_can_move_window(_this: &Object, _sel: Sel) -> BOOL {
        NO
    }

    extern "C" fn opaque_rect_for_window_move_when_in_titlebar(this: &Object, _sel: Sel) -> NSRect {
        unsafe { msg_send![this, bounds] }
    }

    if ns_view == nil {
        return;
    }

    // Transparent full-size content views inherit NSView's empty titlebar opaque rect, causing
    // AppKit/WindowServer to drag the entire window whenever the user drags a tab in the top 32pt.
    // Mark GPUIView as app-owned so only empty tab-bar space moves the window via start_window_move().
    unsafe {
        let view_cls = object_getClass(ns_view as *const Object) as *mut Class;
        let ns_view_cls = class!(NSView) as *const Class;
        if !view_cls.is_null() && !std::ptr::eq(view_cls, ns_view_cls) {
            let add_override = |selector: Sel, imp: Imp| {
                let method = class_getInstanceMethod(ns_view_cls, selector);
                if method.is_null() {
                    return;
                }
                let types = method_getTypeEncoding(method);
                if !types.is_null() {
                    let _ = class_addMethod(view_cls, selector, imp, types);
                }
            };

            add_override(
                sel!(mouseDownCanMoveWindow),
                std::mem::transmute::<extern "C" fn(&Object, Sel) -> BOOL, Imp>(
                    mouse_down_can_move_window,
                ),
            );
            add_override(
                sel!(_opaqueRectForWindowMoveWhenInTitlebar),
                std::mem::transmute::<extern "C" fn(&Object, Sel) -> NSRect, Imp>(
                    opaque_rect_for_window_move_when_in_titlebar,
                ),
            );
        }

        let ns_window: id = msg_send![ns_view, window];
        if ns_window != nil {
            let reset_sel = sel!(_resetDragMargins);
            let responds: BOOL = msg_send![ns_window, respondsToSelector: reset_sel];
            if responds == YES {
                let _: () = msg_send![ns_window, _resetDragMargins];
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn disable_native_titlebar_drag(window: &Window) {
    let Some(ns_view) = appkit_ns_view(window) else {
        return;
    };
    unsafe { install_titlebar_drag_overrides_for_view(ns_view) };
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn disable_native_titlebar_drag(_window: &Window) {}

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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::install_titlebar_drag_overrides_for_view;
    use cocoa::{
        appkit::NSView,
        base::{BOOL, NO, YES, id, nil},
        foundation::{NSPoint, NSRect, NSSize},
    };
    use objc::{class, declare::ClassDecl, msg_send, sel, sel_impl};

    #[test]
    fn titlebar_drag_overrides_mark_subclass_non_draggable_without_mutating_nsview() {
        unsafe {
            let cls = ClassDecl::new("AgentTerminalTitlebarTestView", class!(NSView))
                .expect("test view class should not exist yet")
                .register();
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(600.0, 400.0));
            let view: id = msg_send![cls, alloc];
            let view = NSView::initWithFrame_(view, frame);
            let plain_view: id = msg_send![class!(NSView), alloc];
            let plain_view = NSView::initWithFrame_(plain_view, frame);

            let can_move_before: BOOL = msg_send![view, mouseDownCanMoveWindow];
            let opaque_before: NSRect = msg_send![view, _opaqueRectForWindowMoveWhenInTitlebar];
            assert_eq!(can_move_before, YES);
            assert_eq!(opaque_before.size.width, 0.0);
            assert_eq!(opaque_before.size.height, 0.0);

            install_titlebar_drag_overrides_for_view(view);
            // Calling a second time must remain idempotent.
            install_titlebar_drag_overrides_for_view(view);

            let can_move_after: BOOL = msg_send![view, mouseDownCanMoveWindow];
            let opaque_after: NSRect = msg_send![view, _opaqueRectForWindowMoveWhenInTitlebar];
            assert_eq!(can_move_after, NO);
            assert_eq!(opaque_after.size.width, 600.0);
            assert_eq!(opaque_after.size.height, 400.0);

            // Base NSView class must remain untouched.
            let plain_can_move: BOOL = msg_send![plain_view, mouseDownCanMoveWindow];
            let plain_opaque: NSRect =
                msg_send![plain_view, _opaqueRectForWindowMoveWhenInTitlebar];
            assert_eq!(plain_can_move, YES);
            assert_eq!(plain_opaque.size.width, 0.0);
            assert_eq!(plain_opaque.size.height, 0.0);

            let _: () = msg_send![view, release];
            let _: () = msg_send![plain_view, release];
            assert_ne!(view, nil);
        }
    }
}
