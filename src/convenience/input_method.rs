#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum InputMode {
    Latin,
    Cjk,
    #[default]
    Unknown,
}

pub(crate) fn current_input_mode() -> InputMode {
    platform::current_input_mode()
}

pub(crate) fn select_input_source(source_id: &str) -> Result<(), String> {
    let source_id = source_id.trim();
    if source_id.is_empty() {
        return Err("input source id is empty".to_string());
    }
    platform::select_input_source(source_id)
}

pub(crate) fn sync_text_input_context_to_current_source(
    window: &gpui::Window,
    discard_marked_text: bool,
) {
    platform::sync_text_input_context_to_current_source(window, discard_marked_text);
}

pub(crate) fn discard_text_input_context_marked_text(window: &gpui::Window) {
    platform::discard_text_input_context_marked_text(window);
}

pub(crate) struct InputModeChangeListener {
    receiver: async_channel::Receiver<()>,
    _platform_listener: platform::InputModeChangeListener,
}

impl InputModeChangeListener {
    pub(crate) fn start() -> Option<Self> {
        let (sender, receiver) = async_channel::bounded(1);
        let platform_listener = platform::InputModeChangeListener::new(sender)?;
        Some(Self {
            receiver,
            _platform_listener: platform_listener,
        })
    }

    pub(crate) async fn changed(&self) -> bool {
        self.receiver.recv().await.is_ok()
    }
}

fn classify_input_source(
    source_id: Option<&str>,
    mode_id: Option<&str>,
    languages: &[String],
) -> InputMode {
    const CJK_NEEDLES: &[&str] = &[
        "zh",
        "hans",
        "hant",
        "pinyin",
        "shuangpin",
        "wubi",
        "stroke",
        "zhuyin",
        "cangjie",
        "scim",
        "tcim",
        "rime",
        "sogou",
        "baidu",
        "qq",
        "wetype",
        "doubao",
    ];
    let has_lang = |prefixes: &[&str], contains: &[&str]| {
        languages.iter().any(|lang| {
            let l = lang.to_ascii_lowercase();
            prefixes.iter().any(|p| l.starts_with(p)) || contains.iter().any(|c| l.contains(c))
        })
    };
    if has_lang(&["zh", "ja", "ko"], &["hans", "hant"]) {
        return InputMode::Cjk;
    }
    let haystack =
        format!("{} {}", source_id.unwrap_or(""), mode_id.unwrap_or("")).to_ascii_lowercase();
    if CJK_NEEDLES.iter().any(|n| haystack.contains(n)) {
        return InputMode::Cjk;
    }
    if has_lang(&["en", "fr", "de"], &[])
        || ["keylayout", "abc", "roman"]
            .iter()
            .any(|n| haystack.contains(n))
        || source_id.is_some()
        || mode_id.is_some()
    {
        return InputMode::Latin;
    }
    InputMode::Unknown
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{InputMode, classify_input_source};
    use crate::macos_ax::{appkit_ns_view, autoreleased_nsstring};
    use async_channel::Sender;
    use cocoa::base::{id, nil};
    use objc::{msg_send, sel, sel_impl};
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;
    use std::sync::Arc;

    type CFRef = *const c_void;
    type CFIndex = isize;
    type CFNotificationCallback = extern "C" fn(CFRef, *mut c_void, CFRef, CFRef, CFRef);

    const K_CFSTRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const DELIVER_IMMEDIATELY: i32 = 4;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        static kTISPropertyInputModeID: CFRef;
        static kTISPropertyInputSourceID: CFRef;
        static kTISPropertyInputSourceLanguages: CFRef;
        static kTISNotifySelectedKeyboardInputSourceChanged: CFRef;

        fn TISCopyCurrentKeyboardInputSource() -> CFRef;
        fn TISCreateInputSourceList(properties: CFRef, include_all_installed: u8) -> CFRef;
        fn TISGetInputSourceProperty(input_source: CFRef, property_key: CFRef) -> CFRef;
        fn TISSelectInputSource(input_source: CFRef) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFNotificationCenterAddObserver(
            center: CFRef,
            observer: CFRef,
            call_back: CFNotificationCallback,
            name: CFRef,
            object: CFRef,
            suspension_behavior: i32,
        );
        fn CFNotificationCenterGetDistributedCenter() -> CFRef;
        fn CFNotificationCenterRemoveObserver(
            center: CFRef,
            observer: CFRef,
            name: CFRef,
            object: CFRef,
        );
        fn CFArrayGetCount(the_array: CFRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(the_array: CFRef, idx: CFIndex) -> CFRef;
        fn CFRelease(cf: CFRef);
        fn CFStringGetCString(s: CFRef, buf: *mut c_char, size: CFIndex, encoding: u32) -> u8;
        fn CFStringGetCStringPtr(s: CFRef, encoding: u32) -> *const c_char;
        fn CFStringGetLength(s: CFRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    }

    pub(super) fn current_input_mode() -> InputMode {
        unsafe {
            current_input_source_snapshot()
                .map(|snapshot| {
                    classify_input_source(
                        (!snapshot.source_id.is_empty()).then_some(snapshot.source_id.as_str()),
                        (!snapshot.mode_id.is_empty()).then_some(snapshot.mode_id.as_str()),
                        &snapshot.languages,
                    )
                })
                .unwrap_or(InputMode::Unknown)
        }
    }

    pub(super) fn select_input_source(source_id: &str) -> Result<(), String> {
        unsafe {
            if current_input_source_snapshot()
                .is_some_and(|snapshot| snapshot.source_id == source_id)
            {
                return Ok(());
            }

            // false 只枚举当前启用的输入源；一个未启用的输入源即使安装着，也不能被
            // macOS 菜单正常选中，不应由终端偷偷启用。
            let sources = TISCreateInputSourceList(ptr::null(), 0);
            if sources.is_null() {
                return Err("TISCreateInputSourceList returned null".to_string());
            }

            let count = CFArrayGetCount(sources);
            for index in 0..count {
                let source = CFArrayGetValueAtIndex(sources, index);
                if input_source_string_property(source, kTISPropertyInputSourceID).as_deref()
                    != Some(source_id)
                {
                    continue;
                }
                let status = TISSelectInputSource(source);
                CFRelease(sources);
                return if status == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "TISSelectInputSource failed for {source_id} with OSStatus {status}"
                    ))
                };
            }

            CFRelease(sources);
            Err(format!("enabled input source not found: {source_id}"))
        }
    }

    pub(super) fn sync_text_input_context_to_current_source(
        window: &gpui::Window,
        discard_marked_text: bool,
    ) {
        unsafe {
            let Some(ctx) = text_input_context_for_window(window) else {
                return;
            };
            if discard_marked_text {
                let _: () = msg_send![ctx, discardMarkedText];
            }
            if let Some(snapshot) = current_input_source_snapshot()
                && !snapshot.source_id.is_empty()
            {
                let source_id = autoreleased_nsstring(&snapshot.source_id);
                let _: () = msg_send![ctx, setSelectedKeyboardInputSource: source_id];
                let _: () = msg_send![ctx, invalidateCharacterCoordinates];
            }
        }
    }

    pub(super) fn discard_text_input_context_marked_text(window: &gpui::Window) {
        unsafe {
            let Some(ctx) = text_input_context_for_window(window) else {
                return;
            };
            let _: () = msg_send![ctx, discardMarkedText];
            let _: () = msg_send![ctx, invalidateCharacterCoordinates];
        }
    }

    pub(super) struct InputModeChangeListener {
        center: CFRef,
        observer: *const NotificationObserver,
    }

    struct NotificationObserver {
        sender: Sender<()>,
    }

    impl InputModeChangeListener {
        pub(super) fn new(sender: Sender<()>) -> Option<Self> {
            unsafe {
                let center = CFNotificationCenterGetDistributedCenter();
                if center.is_null() {
                    return None;
                }
                let observer = Arc::into_raw(Arc::new(NotificationObserver { sender }));
                CFNotificationCenterAddObserver(
                    center,
                    observer.cast(),
                    input_source_changed,
                    kTISNotifySelectedKeyboardInputSourceChanged,
                    ptr::null(),
                    DELIVER_IMMEDIATELY,
                );
                Some(Self { center, observer })
            }
        }
    }

    impl Drop for InputModeChangeListener {
        fn drop(&mut self) {
            unsafe {
                CFNotificationCenterRemoveObserver(
                    self.center,
                    self.observer.cast(),
                    kTISNotifySelectedKeyboardInputSourceChanged,
                    ptr::null(),
                );
                drop(Arc::from_raw(self.observer));
            }
        }
    }

    extern "C" fn input_source_changed(
        _: CFRef,
        observer: *mut c_void,
        _: CFRef,
        _: CFRef,
        _: CFRef,
    ) {
        if observer.is_null() {
            return;
        }
        let observer = observer.cast::<NotificationObserver>();
        unsafe {
            Arc::increment_strong_count(observer);
            let _ = Arc::from_raw(observer).sender.try_send(());
        }
    }

    struct InputSourceSnapshot {
        source_id: String,
        mode_id: String,
        languages: Vec<String>,
    }

    unsafe fn current_input_source_snapshot() -> Option<InputSourceSnapshot> {
        unsafe {
            let source = TISCopyCurrentKeyboardInputSource();
            if source.is_null() {
                return None;
            }
            let snapshot = InputSourceSnapshot {
                source_id: input_source_string_property(source, kTISPropertyInputSourceID)
                    .unwrap_or_default(),
                mode_id: input_source_string_property(source, kTISPropertyInputModeID)
                    .unwrap_or_default(),
                languages: input_source_languages(source),
            };
            CFRelease(source);
            Some(snapshot)
        }
    }

    unsafe fn text_input_context_for_window(window: &gpui::Window) -> Option<id> {
        let ns_view = appkit_ns_view(window)?;
        let input_context: id = unsafe { msg_send![ns_view, inputContext] };
        (input_context != nil).then_some(input_context)
    }

    unsafe fn input_source_string_property(source: CFRef, property_key: CFRef) -> Option<String> {
        unsafe { cf_string_to_string(TISGetInputSourceProperty(source, property_key)) }
    }

    unsafe fn input_source_languages(source: CFRef) -> Vec<String> {
        unsafe {
            let array = TISGetInputSourceProperty(source, kTISPropertyInputSourceLanguages);
            if array.is_null() {
                return Vec::new();
            }
            (0..CFArrayGetCount(array))
                .filter_map(|i| cf_string_to_string(CFArrayGetValueAtIndex(array, i)))
                .collect()
        }
    }

    unsafe fn cf_string_to_string(value: CFRef) -> Option<String> {
        if value.is_null() {
            return None;
        }
        unsafe {
            let direct = CFStringGetCStringPtr(value, K_CFSTRING_ENCODING_UTF8);
            if !direct.is_null() {
                return Some(CStr::from_ptr(direct).to_string_lossy().into_owned());
            }
            let max_size = CFStringGetMaximumSizeForEncoding(
                CFStringGetLength(value),
                K_CFSTRING_ENCODING_UTF8,
            );
            if max_size < 0 {
                return None;
            }
            let mut buf = vec![0u8; max_size as usize + 1];
            let ok = CFStringGetCString(
                value,
                buf.as_mut_ptr().cast(),
                buf.len() as CFIndex,
                K_CFSTRING_ENCODING_UTF8,
            );
            if ok == 0 {
                return None;
            }
            let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use async_channel::Sender;

    use super::InputMode;

    pub(super) fn current_input_mode() -> InputMode {
        InputMode::Unknown
    }

    pub(super) fn select_input_source(source_id: &str) -> Result<(), String> {
        Err(format!(
            "selecting input source {source_id} is only supported on macOS"
        ))
    }

    pub(super) fn sync_text_input_context_to_current_source(
        _window: &gpui::Window,
        _discard_marked_text: bool,
    ) {
    }

    pub(super) fn discard_text_input_context_marked_text(_window: &gpui::Window) {}

    pub(super) struct InputModeChangeListener;

    impl InputModeChangeListener {
        pub(super) fn new(_sender: Sender<()>) -> Option<Self> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InputMode, classify_input_source};

    fn languages(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn classifies_apple_abc_as_latin() {
        assert_eq!(
            classify_input_source(Some("com.apple.keylayout.ABC"), None, &languages(&["en"])),
            InputMode::Latin
        );
    }

    #[test]
    fn classifies_chinese_language_as_cjk() {
        assert_eq!(
            classify_input_source(
                Some("com.apple.inputmethod.SCIM.ITABC"),
                None,
                &languages(&["zh-Hans"])
            ),
            InputMode::Cjk
        );
    }

    #[test]
    fn classifies_third_party_pinyin_as_cjk() {
        assert_eq!(
            classify_input_source(Some("com.vendor.inputmethod.pinyin"), None, &languages(&[])),
            InputMode::Cjk
        );
    }

    #[test]
    fn missing_source_is_unknown() {
        assert_eq!(classify_input_source(None, None, &[]), InputMode::Unknown);
    }
}
