//! Clipboard / dropped file & image handling and remote SSH upload.
//!
//! When pasting or dropping files/images inside a local tab, pure-bitmap
//! clipboard images are materialized into the OS temporary directory
//! (`$TMPDIR/rterminal-paste/`) so CLI agents (Antigravity, Codex, Claude Code,
//! etc.) can stat and attach them, and files expire naturally across reboots.
//!
//! When the active tab's foreground PTY process is `ssh`:
//! - Pure clipboard images (`ClipboardEntry::Image`)
//! - Copied files (`ClipboardEntry::ExternalPaths`, e.g. Finder/WeChat Cmd+C)
//! - Dragged-and-dropped local files (`on_external_paths_drop`)
//! - Single-line pasted local image paths (screenshot tools writing paths)
//!
//! These payloads are streamed over the existing SSH connection (reusing
//! `ControlMaster` when configured) to `/tmp/rterminal-paste-$(id -u)/` on the
//! remote host (mode `0700`, cleared across reboots + >24h pruning), and the
//! resulting remote path is bracket-pasted into the PTY.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{ClipboardEntry, ClipboardItem, ImageFormat};
use parking_lot::Mutex;

/// Maximum single-file payload size we will materialize or upload (100 MiB).
pub(crate) const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
const MAX_REMOTE_FILENAME_BYTES: usize = 180;
const WRITE_CHUNK_BYTES: usize = 32 * 1024;
const LOCAL_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const LOCAL_TEMP_SUBDIR: &str = "rterminal-paste";

static FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Recognized image file extensions (used for plain-text local-path detection
/// and TIFF/BMP transcoding).
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "avif", "ico",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SshTarget {
    /// PID of the foreground `ssh` process on this tab's PTY.
    pub(crate) ssh_pid: i32,
    /// Exact `ssh` binary path (from `argv[0]` if absolute and existing) or `"ssh"`.
    pub(crate) ssh_binary: String,
    /// Sanitized connection-related flags copied from the tab's live `ssh` argv.
    pub(crate) connection_args: Vec<String>,
    /// Destination argument (`[user@]host` or `ssh://...`).
    pub(crate) destination: String,
    /// Compact label shown in the floating upload overlay.
    pub(crate) display_host: String,
}

#[derive(Clone, Debug)]
pub(crate) enum ImagePastePayload {
    /// Raw image bytes from the system clipboard (`ClipboardEntry::Image`).
    ClipboardBytes { format: ImageFormat, bytes: Vec<u8> },
    /// Existing local image file(s) from Finder copy, drag-and-drop, or path text.
    LocalFiles(Vec<PathBuf>),
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedImage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) file_name: String,
}

#[derive(Clone, Debug)]
pub(crate) enum UploadProgressEvent {
    Progress {
        current_index: usize,
        total_count: usize,
        sent_bytes: usize,
        total_bytes: usize,
    },
    Finished(Result<Vec<String>, UploadError>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UploadError {
    Canceled,
    Failed(String),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canceled => write!(f, "Image upload canceled"),
            Self::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

/// Race-free cancellation token owning the active `ssh` child handle until it
/// is reaped, so canceling immediately kills the child with zero PID-reuse risk.
#[derive(Default)]
pub(crate) struct UploadCancelToken {
    canceled: AtomicBool,
    active_child: Mutex<Option<Child>>,
}

impl UploadCancelToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        let mut guard = self.active_child.lock();
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }

    /// Register a newly spawned child. Returns `Err(UploadError::Canceled)` if
    /// already canceled, immediately killing and reaping the child.
    fn register_child(&self, mut child: Child) -> Result<(), UploadError> {
        let mut guard = self.active_child.lock();
        if self.canceled.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(UploadError::Canceled);
        }
        *guard = Some(child);
        Ok(())
    }

    fn take_child(&self) -> Option<Child> {
        self.active_child.lock().take()
    }
}

pub(crate) fn is_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

pub(crate) fn all_existing_regular_files(paths: &[PathBuf]) -> bool {
    !paths.is_empty() && paths.iter().all(|p| p.is_file())
}

/// Extract a file/image paste payload from the system clipboard without
/// conflicting with plain text copying.
///
/// - `ExternalPaths`: intercepted whenever all entries are existing regular
///   local files (covers Finder/WeChat `Cmd+C` on images, PDFs, DOCX, etc.;
///   plain text copies never set `ExternalPaths`).
/// - `Image`: raw clipboard bitmap (screenshots, browser "Copy Image").
/// - `String`: only intercepted when `remote_session` is true AND the trimmed
///   text resolves to an existing local *image* file path (avoids hijacking
///   ordinary text like `/etc/hosts` or source file paths).
pub(crate) fn extract_clipboard_image_payload(
    item: &ClipboardItem,
    remote_session: bool,
) -> Option<ImagePastePayload> {
    for entry in item.entries() {
        if let ClipboardEntry::ExternalPaths(ep) = entry {
            let paths = ep.paths().to_vec();
            if all_existing_regular_files(&paths) {
                return Some(ImagePastePayload::LocalFiles(paths));
            }
        }
    }

    for entry in item.entries() {
        if let ClipboardEntry::Image(image) = entry
            && !image.bytes.is_empty()
        {
            return Some(ImagePastePayload::ClipboardBytes {
                format: image.format,
                bytes: image.bytes.clone(),
            });
        }
    }

    if remote_session
        && let Some(text) = item.text()
        && let Some(path) = parse_single_existing_local_image_path(&text)
    {
        return Some(ImagePastePayload::LocalFiles(vec![path]));
    }

    None
}

/// Parse a pasted single-line local image path (raw, single/double quoted,
/// backslash-escaped spaces, or `file://` URL) if that file exists on disk.
pub(crate) fn parse_single_existing_local_image_path(text: &str) -> Option<PathBuf> {
    let candidate = parse_candidate_local_image_path(text)?;
    (is_image_path(&candidate) && candidate.is_file()).then_some(candidate)
}

fn parse_candidate_local_image_path(text: &str) -> Option<PathBuf> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }

    let unquoted = if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        inner.replace("'\\''", "'")
    } else if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        percent_decode_path(path_part)?
    } else {
        unescape_shell_path(trimmed)
    };

    if !unquoted.starts_with('/') {
        return None;
    }

    let path = PathBuf::from(unquoted);
    is_image_path(&path).then_some(path)
}

fn unescape_shell_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Format file paths for pasting into a CLI agent prompt.
///
/// Clean paths without whitespace or shell metacharacters are emitted verbatim
/// so CLIs always recognize them; paths with spaces/special characters are
/// single-quote escaped.
pub(crate) fn format_paths_for_paste(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| {
            if path_needs_shell_quoting(p) {
                format!("'{}'", p.replace('\'', "'\\''"))
            } else {
                p.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn path_needs_shell_quoting(path: &str) -> bool {
    path.is_empty()
        || path.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '\'' | '"'
                        | '\\'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '$'
                        | '`'
                        | '&'
                        | '|'
                        | ';'
                        | '<'
                        | '>'
                        | '*'
                        | '?'
                        | '#'
                        | '!'
                )
        })
}

/// Prepare one or more files/images from a clipboard/drop payload (normalizing
/// raw TIFF/BMP/ICO clipboard bitmaps to PNG, preserving general document/media
/// files verbatim with a readable sanitized filename, and enforcing size bounds).
pub(crate) fn prepare_images(payload: ImagePastePayload) -> Result<Vec<PreparedImage>, String> {
    match payload {
        ImagePastePayload::ClipboardBytes { format, bytes } => {
            let (normalized_bytes, ext) = normalize_clipboard_image_bytes(format, bytes)?;
            validate_upload_size(normalized_bytes.len())?;
            let file_name = generate_image_filename(&normalized_bytes, ext);
            Ok(vec![PreparedImage {
                bytes: normalized_bytes,
                file_name,
            }])
        }
        ImagePastePayload::LocalFiles(paths) => {
            let mut prepared = Vec::with_capacity(paths.len());
            for path in paths {
                let meta = std::fs::metadata(&path)
                    .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
                validate_upload_size(meta.len() as usize)?;
                let raw_bytes = std::fs::read(&path)
                    .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
                validate_upload_size(raw_bytes.len())?;

                let raw_ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase());

                let (bytes, ext) = match raw_ext.as_deref() {
                    Some("tif" | "tiff" | "bmp") => match transcode_to_png(&raw_bytes) {
                        Ok(png) => (png, Some("png".to_string())),
                        Err(_) => (raw_bytes, raw_ext),
                    },
                    Some("jpeg") => (raw_bytes, Some("jpg".to_string())),
                    Some(e) if !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()) => {
                        (raw_bytes, Some(e.to_string()))
                    }
                    _ => (raw_bytes, None),
                };

                validate_upload_size(bytes.len())?;
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let file_name = generate_upload_filename(stem, &bytes, ext.as_deref());
                prepared.push(PreparedImage { bytes, file_name });
            }
            if prepared.is_empty() {
                return Err("no files to upload".to_string());
            }
            Ok(prepared)
        }
    }
}

fn validate_upload_size(len: usize) -> Result<(), String> {
    if len == 0 {
        return Err("file is empty".to_string());
    }
    if len > MAX_UPLOAD_BYTES {
        return Err(format!(
            "file too large ({:.1} MB > {} MB limit)",
            len as f64 / (1024.0 * 1024.0),
            MAX_UPLOAD_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

fn normalize_clipboard_image_bytes(
    format: ImageFormat,
    bytes: Vec<u8>,
) -> Result<(Vec<u8>, &'static str), String> {
    match format {
        ImageFormat::Png => Ok((bytes, "png")),
        ImageFormat::Jpeg => Ok((bytes, "jpg")),
        ImageFormat::Webp => Ok((bytes, "webp")),
        ImageFormat::Gif => Ok((bytes, "gif")),
        ImageFormat::Svg => Ok((bytes, "svg")),
        ImageFormat::Tiff | ImageFormat::Bmp | ImageFormat::Ico => {
            let png = transcode_to_png(&bytes)?;
            Ok((png, "png"))
        }
    }
}

fn transcode_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(bytes)
        .map_err(|err| format!("failed to decode clipboard image: {err}"))?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .map_err(|err| format!("failed to encode PNG: {err}"))?;
    Ok(out.into_inner())
}

/// Generate a strictly safe ASCII filename for raw clipboard bitmaps
/// (`img-<epoch_ms>-<seq>-<hash>.<ext>`).
pub(crate) fn generate_image_filename(bytes: &[u8], ext: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let digest = content_digest(bytes);
    let safe_ext: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let safe_ext = if safe_ext.is_empty() {
        "png"
    } else {
        safe_ext.as_str()
    };
    format!("img-{ts}-{seq}-{digest:012x}.{safe_ext}")
}

/// Generate a collision-free, shell-safe remote filename that preserves a
/// readable sanitized stem (including CJK/Unicode letters & digits, replacing
/// whitespace and punctuation with `_`) plus a short content hash and original
/// extension.
pub(crate) fn generate_upload_filename(raw_stem: &str, bytes: &[u8], ext: Option<&str>) -> String {
    let seq = FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let digest = content_digest(bytes);
    let safe_ext: Option<String> = ext.and_then(|e| {
        let cleaned: String = e
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .take(16)
            .collect();
        (!cleaned.is_empty()).then_some(cleaned)
    });
    let suffix = match &safe_ext {
        Some(ext) => format!("-{seq}-{digest:08x}.{ext}"),
        None => format!("-{seq}-{digest:08x}"),
    };

    let stem_budget = MAX_REMOTE_FILENAME_BYTES.saturating_sub(suffix.len());
    let sanitized_stem = sanitize_filename_stem(raw_stem, stem_budget);
    if sanitized_stem.is_empty() {
        format!("file{suffix}")
    } else {
        format!("{sanitized_stem}{suffix}")
    }
}

fn content_digest(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.len().hash(&mut hasher);
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn sanitize_filename_stem(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        let mapped = if ch.is_alphanumeric() {
            prev_sep = false;
            ch
        } else if matches!(ch, '-' | '_') {
            if out.is_empty() || prev_sep {
                continue;
            }
            prev_sep = true;
            ch
        } else {
            if out.is_empty() || prev_sep {
                continue;
            }
            prev_sep = true;
            '_'
        };

        if out.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        out.push(mapped);
    }
    while out.ends_with(['_', '-']) {
        out.pop();
    }
    out
}

/// Save a local clipboard bitmap into the per-user temp directory
/// (`$TMPDIR/rterminal-paste/`, mode 0700), pruning files older than 24h, and
/// return the materialized absolute path.
pub(crate) fn save_local_clipboard_image(
    format: ImageFormat,
    bytes: Vec<u8>,
) -> Result<PathBuf, String> {
    let mut images = prepare_images(ImagePastePayload::ClipboardBytes { format, bytes })?;
    let image = images.pop().ok_or_else(|| "empty image".to_string())?;
    let dir = local_paste_temp_dir();
    ensure_private_dir(&dir)?;
    prune_stale_local_cache(&dir);

    let dst = dir.join(&image.file_name);
    let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), image.file_name));
    std::fs::write(&tmp, &image.bytes)
        .map_err(|err| format!("failed to write temp image: {err}"))?;
    if let Err(err) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to finalize local image: {err}"));
    }
    Ok(dst)
}

fn local_paste_temp_dir() -> PathBuf {
    std::env::temp_dir().join(LOCAL_TEMP_SUBDIR)
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn prune_stale_local_cache(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Ok(modified) = meta.modified()
            && let Ok(age) = now.duration_since(modified)
            && age > LOCAL_CACHE_TTL
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Format bytes concisely for the floating upload overlay (e.g. `420 KB`, `1.4 MB`).
pub(crate) fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Build the POSIX `sh -c` command that atomically saves stdin into
/// `/tmp/rterminal-paste-$(id -u)/<file_name>` (mode 0700, verified non-symlink
/// and owned by the current user) and prints the resolved absolute remote path.
pub(crate) fn build_remote_save_command(file_name: &str) -> Result<String, String> {
    if file_name.is_empty()
        || file_name.len() > MAX_REMOTE_FILENAME_BYTES
        || file_name.starts_with(['.', '-'])
        || file_name.contains("..")
        || !file_name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!("unsafe remote filename: {file_name}"));
    }

    // Single-quoted script works identically whether the remote login shell is
    // bash, zsh, dash, sh, or fish. Uses `/tmp/rterminal-paste-$(id -u)` so
    // uploaded files expire automatically on reboot while remaining isolated
    // per user and resilient to symlink pre-creation attacks.
    Ok(format!(
        "sh -c 'dir=\"/tmp/rterminal-paste-$(id -u)\"; \
         if [ -L \"$dir\" ]; then exit 1; fi; \
         mkdir -p -m 700 \"$dir\" && [ -d \"$dir\" ] && [ ! -L \"$dir\" ] && [ -O \"$dir\" ] && chmod 700 \"$dir\" && \
         (find \"$dir\" -maxdepth 1 -type f -mtime +1 -exec rm -f {{}} + 2>/dev/null || true) && \
         tmp=\"$dir/.tmp-$$-{file_name}\" && \
         dst=\"$dir/{file_name}\" && \
         trap \"rm -f \\\"$tmp\\\"\" EXIT INT TERM HUP && \
         cat > \"$tmp\" && \
         mv -f \"$tmp\" \"$dst\" && \
         printf \"%s\\n\" \"$dst\"'"
    ))
}

/// Build the full `ssh` argv for uploading a single image file non-interactively.
pub(crate) fn build_ssh_upload_args(target: &SshTarget, remote_cmd: &str) -> Vec<String> {
    // OpenSSH uses the FIRST obtained value for each option, so putting safety
    // options first overrides any conflicting settings in ~/.ssh/config or
    // user flags while still reusing an active ControlPath socket.
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ClearAllForwardings=yes".to_string(),
        "-o".to_string(),
        "RequestTTY=no".to_string(),
        "-o".to_string(),
        "ForwardAgent=no".to_string(),
        "-o".to_string(),
        "ForwardX11=no".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=5".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=2".to_string(),
    ];
    args.extend(target.connection_args.iter().cloned());
    args.push("--".to_string());
    args.push(target.destination.clone());
    args.push(remote_cmd.to_string());
    args
}

/// Upload a prepared list of images sequentially over SSH, emitting progress
/// updates and honoring immediate cancellation via `cancel`.
pub(crate) fn upload_images_over_ssh(
    target: &SshTarget,
    payload: ImagePastePayload,
    cancel: &UploadCancelToken,
    progress_tx: &async_channel::Sender<UploadProgressEvent>,
) -> Result<Vec<String>, UploadError> {
    if cancel.is_canceled() {
        return Err(UploadError::Canceled);
    }

    let images = prepare_images(payload).map_err(UploadError::Failed)?;
    let total_count = images.len();
    let mut remote_paths = Vec::with_capacity(total_count);

    for (idx, image) in images.into_iter().enumerate() {
        if cancel.is_canceled() {
            return Err(UploadError::Canceled);
        }
        let remote_path = upload_single_image_over_ssh(
            target,
            &image,
            idx + 1,
            total_count,
            cancel,
            progress_tx,
        )?;
        remote_paths.push(remote_path);
    }

    Ok(remote_paths)
}

fn upload_single_image_over_ssh(
    target: &SshTarget,
    image: &PreparedImage,
    current_index: usize,
    total_count: usize,
    cancel: &UploadCancelToken,
    progress_tx: &async_channel::Sender<UploadProgressEvent>,
) -> Result<String, UploadError> {
    let remote_cmd = build_remote_save_command(&image.file_name).map_err(UploadError::Failed)?;
    let args = build_ssh_upload_args(target, &remote_cmd);
    let total_bytes = image.bytes.len();

    let _ = progress_tx.try_send(UploadProgressEvent::Progress {
        current_index,
        total_count,
        sent_bytes: 0,
        total_bytes,
    });

    let mut cmd = Command::new(&target.ssh_binary);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| UploadError::Failed(format!("failed to start ssh: {err}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| UploadError::Failed("ssh stdin unavailable".to_string()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| UploadError::Failed("ssh stdout unavailable".to_string()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| UploadError::Failed("ssh stderr unavailable".to_string()))?;

    cancel.register_child(child)?;

    // Drain stderr concurrently so a verbose SSH warning can never deadlock
    // stdout/stdin pipes.
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let mut sent = 0usize;
    let mut last_progress_at = Instant::now();
    let mut write_err: Option<std::io::Error> = None;
    for chunk in image.bytes.chunks(WRITE_CHUNK_BYTES) {
        if cancel.is_canceled() {
            drop(stdin);
            reap_child(cancel);
            let _ = stderr_handle.join();
            return Err(UploadError::Canceled);
        }
        if let Err(err) = stdin.write_all(chunk) {
            write_err = Some(err);
            break;
        }
        sent += chunk.len();
        if sent == total_bytes || last_progress_at.elapsed() >= Duration::from_millis(50) {
            last_progress_at = Instant::now();
            let _ = progress_tx.try_send(UploadProgressEvent::Progress {
                current_index,
                total_count,
                sent_bytes: sent,
                total_bytes,
            });
        }
    }
    let _ = stdin.flush();
    drop(stdin);

    let mut stdout_buf = Vec::new();
    let _ = stdout.read_to_end(&mut stdout_buf);
    let stderr_text = stderr_handle.join().unwrap_or_default();
    let status = reap_child(cancel);

    if cancel.is_canceled() {
        return Err(UploadError::Canceled);
    }

    let ok_status = status.is_some_and(|s| s.success());
    if !ok_status {
        let detail = summarize_ssh_error(&stderr_text, write_err.as_ref());
        return Err(UploadError::Failed(detail));
    }

    let remote_path = String::from_utf8_lossy(&stdout_buf)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if remote_path.is_empty() || !remote_path.starts_with('/') {
        return Err(UploadError::Failed(
            "remote host returned unexpected path".to_string(),
        ));
    }
    Ok(remote_path)
}

fn reap_child(cancel: &UploadCancelToken) -> Option<std::process::ExitStatus> {
    cancel.take_child().and_then(|mut c| c.wait().ok())
}

fn summarize_ssh_error(stderr: &str, write_err: Option<&std::io::Error>) -> String {
    let first_line = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("permission denied") || lower.contains("batchmode") {
        "SSH auth failed (enable ControlMaster auto in ~/.ssh/config or ssh-agent)".to_string()
    } else if !first_line.is_empty() {
        format!("SSH upload failed: {first_line}")
    } else if let Some(err) = write_err {
        format!("SSH upload write failed: {err}")
    } else {
        "SSH upload failed".to_string()
    }
}

/// Parse an OpenSSH `ssh` command's `argv` into a reusable `SshTarget`.
///
/// Rejects non-interactive helper invocations (`-W`, `-O`, `-N`, `-G`, `-Q`, `-V`)
/// so `-J` / `ProxyCommand` child `ssh` processes are never mistaken for the
/// outer interactive session.
pub(crate) fn parse_ssh_command_args(ssh_pid: i32, argv: &[String]) -> Option<SshTarget> {
    let first = argv.first()?;
    let base_name = Path::new(first).file_name()?.to_str()?;
    if base_name != "ssh" {
        return None;
    }

    let mut connection_args: Vec<String> = Vec::new();
    let mut destination: Option<String> = None;
    let mut i = 1usize;

    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            destination = argv.get(i + 1).cloned();
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            destination = Some(arg.clone());
            break;
        }

        let bytes = arg.as_bytes();
        let mut j = 1usize;
        while j < bytes.len() {
            let opt = bytes[j] as char;
            j += 1;
            match opt {
                // Boolean flags to keep
                '4' | '6' | 'C' => {
                    connection_args.push(format!("-{opt}"));
                }
                // Non-interactive / query / forward-only flags -> not a remote shell
                'G' | 'N' | 'V' => return None,
                // Boolean flags to drop
                'A' | 'a' | 'f' | 'g' | 'K' | 'k' | 'M' | 'n' | 'q' | 's' | 'T' | 't' | 'v'
                | 'X' | 'x' | 'Y' | 'y' | 'Z' => {}
                // Flags taking an argument
                'B' | 'b' | 'c' | 'D' | 'E' | 'e' | 'F' | 'I' | 'i' | 'J' | 'L' | 'l' | 'm'
                | 'O' | 'o' | 'P' | 'p' | 'Q' | 'R' | 'S' | 'W' | 'w' => {
                    let val = if j < bytes.len() {
                        let rest = arg[j..].to_string();
                        j = bytes.len();
                        rest
                    } else {
                        i += 1;
                        argv.get(i)?.clone()
                    };

                    match opt {
                        // Control commands, queries, and ProxyCommand `-W` helpers
                        'O' | 'Q' | 'W' => return None,
                        // Forwarding / tunnel / escape / log flags to drop
                        'D' | 'E' | 'e' | 'L' | 'R' | 'w' => {}
                        // `-o key=val`: keep connection options, drop conflicting ones
                        'o' => {
                            if should_keep_ssh_dash_o(&val) {
                                connection_args.push("-o".to_string());
                                connection_args.push(val);
                            }
                        }
                        // Connection flags to keep
                        'B' | 'b' | 'c' | 'F' | 'I' | 'i' | 'J' | 'l' | 'm' | 'P' | 'p' | 'S' => {
                            connection_args.push(format!("-{opt}"));
                            connection_args.push(val);
                        }
                        _ => unreachable!(),
                    }
                }
                // Unknown option: bail rather than mis-parsing its argument as destination.
                _ => return None,
            }
        }
        i += 1;
    }

    let destination = destination.filter(|d| !d.is_empty())?;
    let display_host = format_display_host(&destination);
    let ssh_binary = if first.starts_with('/') && Path::new(first).is_file() {
        first.clone()
    } else {
        "ssh".to_string()
    };

    Some(SshTarget {
        ssh_pid,
        ssh_binary,
        connection_args,
        destination,
        display_host,
    })
}

fn should_keep_ssh_dash_o(option: &str) -> bool {
    let trimmed = option.trim();
    if trimmed.is_empty() {
        return false;
    }
    let key = trimmed
        .split(|c: char| c == '=' || c.is_ascii_whitespace())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(
        key.as_str(),
        "" | "remotecommand"
            | "requesttty"
            | "localforward"
            | "remoteforward"
            | "dynamicforward"
            | "clearallforwardings"
            | "batchmode"
            | "controlmaster"
            | "controlpersist"
            | "forwardagent"
            | "forwardx11"
            | "forwardx11trusted"
            | "tunnel"
            | "stdinnull"
            | "forkafterauthentication"
            | "escapechar"
            | "sessiontype"
    )
}

fn format_display_host(destination: &str) -> String {
    let stripped = destination.strip_prefix("ssh://").unwrap_or(destination);
    let stripped = stripped.split('/').next().unwrap_or(stripped);
    if stripped.chars().count() <= 32 {
        stripped.to_string()
    } else {
        let truncated: String = stripped.chars().take(29).collect();
        format!("{truncated}...")
    }
}

/// Parse macOS `KERN_PROCARGS2` raw buffer into `argv`.
pub(crate) fn parse_kern_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes(buf[0..4].try_into().ok()?);
    if argc <= 0 || argc > 4096 {
        return None;
    }

    let mut pos = 4usize;
    // Skip NUL-terminated exec_path
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    // Skip alignment NUL padding before argv[0]
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }

    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if pos >= buf.len() {
            break;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        args.push(String::from_utf8_lossy(&buf[start..pos]).into_owned());
        if pos < buf.len() {
            pos += 1;
        }
    }

    (!args.is_empty()).then_some(args)
}

/// Detect whether the tab's foreground PTY process group is running an
/// interactive `ssh` session and extract its target/options.
pub(crate) fn detect_active_ssh_target(fg_pgid: i32) -> Option<SshTarget> {
    if fg_pgid <= 0 {
        return None;
    }
    platform::detect_active_ssh_target(fg_pgid)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_int, c_void};

    use super::{SshTarget, parse_kern_procargs2, parse_ssh_command_args};

    const PROC_PGRP_ONLY: u32 = 2;
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;

    unsafe extern "C" {
        fn proc_listpids(
            proc_type: u32,
            typeinfo: u32,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn sysctl(
            name: *mut c_int,
            namelen: u32,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }

    pub(super) fn detect_active_ssh_target(fg_pgid: i32) -> Option<SshTarget> {
        // Check the group leader PID first so an outer `ssh -J jump target`
        // always wins over any helper child in the same process group.
        if let Some(argv) = read_process_argv(fg_pgid)
            && let Some(target) = parse_ssh_command_args(fg_pgid, &argv)
        {
            return Some(target);
        }

        let mut pids = list_pids_in_pgrp(fg_pgid);
        pids.sort_unstable();
        for pid in pids {
            if pid <= 0 || pid == fg_pgid {
                continue;
            }
            if let Some(argv) = read_process_argv(pid)
                && let Some(target) = parse_ssh_command_args(pid, &argv)
            {
                return Some(target);
            }
        }
        None
    }

    fn list_pids_in_pgrp(pgid: i32) -> Vec<i32> {
        let mut capacity = 64usize;
        for _ in 0..3 {
            let mut buf = vec![0i32; capacity];
            let byte_len = (buf.len() * std::mem::size_of::<i32>()) as c_int;
            let ret = unsafe {
                proc_listpids(
                    PROC_PGRP_ONLY,
                    pgid as u32,
                    buf.as_mut_ptr().cast::<c_void>(),
                    byte_len,
                )
            };
            if ret <= 0 {
                return Vec::new();
            }
            let count = (ret as usize) / std::mem::size_of::<i32>();
            if count < capacity {
                buf.truncate(count);
                return buf;
            }
            capacity *= 2;
        }
        Vec::new()
    }

    pub(super) fn read_process_argv(pid: i32) -> Option<Vec<String>> {
        let mut mib = [CTL_KERN, KERN_PROCARGS2, pid];
        let mut size: usize = 0;
        let ret = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if ret != 0 || size < 4 {
            return None;
        }

        let mut buf = vec![0u8; size.saturating_add(256)];
        let mut actual_size = buf.len();
        let ret = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast::<c_void>(),
                &mut actual_size,
                std::ptr::null_mut(),
                0,
            )
        };
        if ret != 0 || actual_size < 4 {
            return None;
        }
        buf.truncate(actual_size);
        parse_kern_procargs2(&buf)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::SshTarget;

    pub(super) fn detect_active_ssh_target(_fg_pgid: i32) -> Option<SshTarget> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_ssh_simple_host_and_remote_tmux_command() {
        let target = parse_ssh_command_args(
            42,
            &s(&["ssh", "-t", "devbox", "tmux", "attach", "-t", "main"]),
        )
        .expect("should parse interactive ssh");
        assert_eq!(target.ssh_pid, 42);
        assert_eq!(target.ssh_binary, "ssh");
        assert_eq!(target.destination, "devbox");
        assert_eq!(target.display_host, "devbox");
        assert!(target.connection_args.is_empty());
    }

    #[test]
    fn parse_ssh_preserves_connection_flags_and_strips_forwarding_and_tty() {
        let target = parse_ssh_command_args(
            99,
            &s(&[
                "/usr/bin/ssh",
                "-4At",
                "-p",
                "2222",
                "-i",
                "/Users/alice/.ssh/id_ed25519",
                "-J",
                "bastion",
                "-L",
                "8080:localhost:8080",
                "-R",
                "9000:localhost:9000",
                "-D",
                "1080",
                "-o",
                "ControlPath=~/.ssh/cm-%C",
                "-o",
                "RequestTTY=force",
                "-o",
                "LocalForward=3000 localhost:3000",
                "ubuntu@10.0.0.5",
                "tmux",
            ]),
        )
        .expect("should parse complex ssh argv");

        assert_eq!(target.destination, "ubuntu@10.0.0.5");
        assert_eq!(target.display_host, "ubuntu@10.0.0.5");
        assert_eq!(
            target.connection_args,
            s(&[
                "-4",
                "-p",
                "2222",
                "-i",
                "/Users/alice/.ssh/id_ed25519",
                "-J",
                "bastion",
                "-o",
                "ControlPath=~/.ssh/cm-%C",
            ])
        );
    }

    #[test]
    fn parse_ssh_handles_attached_option_arguments_and_double_dash() {
        let target = parse_ssh_command_args(
            7,
            &s(&["ssh", "-p2200", "-ladmin", "-F/tmp/ssh_cfg", "--", "prod"]),
        )
        .expect("should parse attached option values");
        assert_eq!(target.destination, "prod");
        assert_eq!(
            target.connection_args,
            s(&["-p", "2200", "-l", "admin", "-F", "/tmp/ssh_cfg"])
        );
    }

    #[test]
    fn parse_ssh_rejects_proxy_helper_and_non_shell_modes() {
        // ProxyCommand / -J child helper
        assert!(parse_ssh_command_args(10, &s(&["ssh", "-W", "[target]:22", "bastion"])).is_none());
        // Port-forward-only no-shell mode
        assert!(
            parse_ssh_command_args(11, &s(&["ssh", "-N", "-L", "80:127.0.0.1:80", "h"])).is_none()
        );
        // Control master check
        assert!(parse_ssh_command_args(12, &s(&["ssh", "-O", "check", "devbox"])).is_none());
        // Non-ssh binary
        assert!(parse_ssh_command_args(13, &s(&["ssh-agent", "-s"])).is_none());
        assert!(parse_ssh_command_args(14, &s(&["scp", "a.png", "devbox:/tmp/"])).is_none());
    }

    #[test]
    fn parse_kern_procargs2_extracts_argv_past_exec_path_and_padding() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&3i32.to_ne_bytes());
        buf.extend_from_slice(b"/usr/bin/ssh\0\0\0\0");
        buf.extend_from_slice(b"ssh\0-p2222\0devbox\0HOME=/Users/alice\0");

        let argv = parse_kern_procargs2(&buf).expect("should parse procargs2");
        assert_eq!(argv, s(&["ssh", "-p2222", "devbox"]));
    }

    #[test]
    fn parse_candidate_local_image_paths_handles_quotes_escapes_and_file_urls() {
        assert_eq!(
            parse_candidate_local_image_path("/Users/alice/shot.png"),
            Some(PathBuf::from("/Users/alice/shot.png"))
        );
        assert_eq!(
            parse_candidate_local_image_path("'/Users/alice/My Shot.PNG'"),
            Some(PathBuf::from("/Users/alice/My Shot.PNG"))
        );
        assert_eq!(
            parse_candidate_local_image_path("/Users/alice/My\\ Shot.jpg"),
            Some(PathBuf::from("/Users/alice/My Shot.jpg"))
        );
        assert_eq!(
            parse_candidate_local_image_path("file:///Users/alice/My%20Shot.webp"),
            Some(PathBuf::from("/Users/alice/My Shot.webp"))
        );
        // Non-image, multi-line, or relative paths are ignored
        assert!(parse_candidate_local_image_path("/Users/alice/notes.txt").is_none());
        assert!(parse_candidate_local_image_path("relative/shot.png").is_none());
        assert!(parse_candidate_local_image_path("/a.png\n/b.png").is_none());
    }

    #[test]
    fn format_paths_for_paste_leaves_clean_paths_unquoted_and_escapes_spaces() {
        assert_eq!(
            format_paths_for_paste(&s(&["/tmp/rterminal-paste-1000/img-1.png"])),
            "/tmp/rterminal-paste-1000/img-1.png"
        );
        assert_eq!(
            format_paths_for_paste(&s(&["/Users/alice/My Shot.png", "/tmp/a'b.png"])),
            "'/Users/alice/My Shot.png' '/tmp/a'\\''b.png'"
        );
    }

    #[test]
    fn build_remote_save_command_works_with_posix_sh() {
        let name = format!("img-test-{}-abcdef012345.png", std::process::id());
        let cmd_str = build_remote_save_command(&name).unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd_str)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"PNGDATA").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "remote save script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let saved_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert!(saved_path.starts_with("/tmp/rterminal-paste-"));
        assert!(saved_path.ends_with(&format!("/{name}")));
        assert_eq!(std::fs::read(&saved_path).unwrap(), b"PNGDATA");

        let _ = std::fs::remove_file(&saved_path);
    }

    #[test]
    fn build_remote_save_command_rejects_unsafe_filenames() {
        assert!(build_remote_save_command("../evil.png").is_err());
        assert!(build_remote_save_command("a b.png").is_err());
        assert!(build_remote_save_command("a;rm -rf /.png").is_err());
        assert!(build_remote_save_command(".hidden.png").is_err());
    }

    #[test]
    fn transcode_tiff_or_bmp_to_png_produces_valid_png() {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        let mut bmp_buf = Cursor::new(Vec::new());
        img.write_to(&mut bmp_buf, image::ImageFormat::Bmp).unwrap();

        let (png_bytes, ext) =
            normalize_clipboard_image_bytes(ImageFormat::Bmp, bmp_buf.into_inner()).unwrap();
        assert_eq!(ext, "png");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_read_own_process_argv_succeeds() {
        let pid = std::process::id() as i32;
        let argv = platform::read_process_argv(pid).expect("should read current process argv");
        assert!(!argv.is_empty());
    }

    #[test]
    fn upload_cancel_token_immediately_kills_registered_child() {
        let token = Arc::new(UploadCancelToken::new());
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        token.register_child(child).unwrap();

        let started = Instant::now();
        token.cancel();
        let status = reap_child(&token).expect("child should exit after kill");
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn extract_clipboard_prefers_external_image_paths_over_bare_filename_string() {
        let tmp_dir =
            std::env::temp_dir().join(format!("rterminal-clip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let img_path = tmp_dir.join("shot.png");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\n").unwrap();

        // Simulate macOS Finder Cmd+C: ExternalPaths + bare filename String.
        let item = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(gpui::ExternalPaths(vec![img_path.clone()].into())),
                ClipboardEntry::String(gpui::ClipboardString::new("shot.png".to_string())),
            ],
        };

        let extracted = extract_clipboard_image_payload(&item, false)
            .expect("should extract Finder image path even locally");
        match extracted {
            ImagePastePayload::LocalFiles(paths) => assert_eq!(paths, vec![img_path.clone()]),
            other => panic!("expected LocalFiles, got {other:?}"),
        }

        // Plain path text is intercepted only in remote SSH sessions.
        let path_text_item = ClipboardItem::new_string(img_path.to_string_lossy().into_owned());
        assert!(extract_clipboard_image_payload(&path_text_item, false).is_none());
        let remote_extracted = extract_clipboard_image_payload(&path_text_item, true)
            .expect("remote session should intercept local image path text");
        match remote_extracted {
            ImagePastePayload::LocalFiles(paths) => assert_eq!(paths, vec![img_path]),
            other => panic!("expected LocalFiles, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn build_ssh_upload_args_puts_safety_overrides_before_user_args() {
        let target = SshTarget {
            ssh_pid: 1,
            ssh_binary: "ssh".to_string(),
            connection_args: s(&["-p", "2222", "-o", "ControlPath=~/.ssh/cm-%C"]),
            destination: "devbox".to_string(),
            display_host: "devbox".to_string(),
        };
        let args = build_ssh_upload_args(&target, "sh -c true");
        let batch_pos = args.iter().position(|a| a == "BatchMode=yes").unwrap();
        let port_pos = args.iter().position(|a| a == "-p").unwrap();
        let sep_pos = args.iter().position(|a| a == "--").unwrap();
        assert!(batch_pos < port_pos);
        assert!(port_pos < sep_pos);
        assert_eq!(args[sep_pos + 1], "devbox");
        assert_eq!(args[sep_pos + 2], "sh -c true");
    }

    #[test]
    fn general_document_external_paths_and_cjk_filename_save_work_without_text_conflict() {
        let tmp_dir =
            std::env::temp_dir().join(format!("rterminal-doc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let doc_path = tmp_dir.join("示例文档·测试-说明.docx");
        std::fs::write(&doc_path, b"PK\x03\x04fake-docx-bytes").unwrap();

        // 1. Copying a .docx file in Finder/WeChat sets ExternalPaths -> intercepted!
        let finder_doc = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(gpui::ExternalPaths(vec![doc_path.clone()].into())),
                ClipboardEntry::String(gpui::ClipboardString::new(
                    "示例文档·测试-说明.docx".to_string(),
                )),
            ],
        };
        let payload = extract_clipboard_image_payload(&finder_doc, true)
            .expect("copied docx file should be extracted");
        let prepared = prepare_images(payload).expect("prepare docx");
        assert_eq!(prepared.len(), 1);
        assert!(prepared[0].file_name.starts_with("示例文档_测试-说明-"));
        assert!(prepared[0].file_name.ends_with(".docx"));
        assert_eq!(prepared[0].bytes, b"PK\x03\x04fake-docx-bytes");

        // 2. Plain text containing a non-image file path does NOT hijack text paste!
        let plain_text_doc = ClipboardItem::new_string(doc_path.to_string_lossy().into_owned());
        assert!(extract_clipboard_image_payload(&plain_text_doc, true).is_none());

        // 3. Directories are NOT treated as regular uploadable files.
        assert!(!all_existing_regular_files(std::slice::from_ref(&tmp_dir)));

        // 4. Remote POSIX sh command handles CJK filename cleanly in /tmp end-to-end.
        let cmd_str = build_remote_save_command(&prepared[0].file_name).unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd_str)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&prepared[0].bytes)
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "cjk remote save failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let saved_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert!(saved_path.starts_with("/tmp/rterminal-paste-"));
        assert!(saved_path.ends_with(&prepared[0].file_name));
        assert_eq!(
            std::fs::read(&saved_path).unwrap(),
            b"PK\x03\x04fake-docx-bytes"
        );

        let _ = std::fs::remove_file(&saved_path);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
