//! Images and documents waiting in the composer. Ctrl+V, file drops, and the paperclip button
//! add them: images upload to the daemon and pass their ids with the prompt; documents attach as
//! safe `[file: <abs_path>]` references without copying bytes into RAM or daemon storage.

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, Div, ExternalPaths, ImageFormat, ObjectFit, PathPromptOptions, div, img,
    px,
};
use std::collections::HashMap;
use std::io::{Cursor, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hrn_desk_core::protocol::{
    CAP_ATTACHMENTS, MAX_ATTACHMENT_BYTES, MAX_DOCUMENT_BYTES, MAX_PROMPT_ATTACHMENTS, TabDto,
    sniff_image,
};
use hrn_desk_core::streams;

use crate::desk::{Backend, Desk, now_ms};
use crate::theme::{W2, W3, W4, fail, ink, mono, tone};

pub(crate) const DROP_EXTS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];
const THUMB: f32 = 44.;
const CHIP_W: f32 = 236.;
const CHIP_H: f32 = THUMB + 8.;
const CHIP_GAP: f32 = 8.;
const TRAY_PAD_X: f32 = 14.;
const ERROR_LINE: f32 = 17.;
const BUBBLE_THUMB: f32 = 96.;

/// Decode limits for previews: a side, all pixels of one frame, and GIF frames.
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_GIF_FRAMES: usize = 1000;
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
/// Previews are re-encoded to at most this many pixels a side.
const PREVIEW_PX: u32 = 384;

/// A preview handed to gpui: always a small single-frame PNG made off the UI thread.
#[derive(Clone)]
pub(crate) enum Thumb {
    Pending,
    Ready(Arc<gpui::Image>),
    Failed,
}

#[derive(Clone)]
pub(crate) enum AttachmentKind {
    Image { bytes: Arc<Vec<u8>>, thumb: Thumb },
    File { path: PathBuf },
}

#[derive(Clone)]
pub(crate) struct Attachment {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub kind: AttachmentKind,
}

impl Attachment {
    pub(crate) fn is_image(&self) -> bool {
        matches!(self.kind, AttachmentKind::Image { .. })
    }

    #[cfg(test)]
    pub(crate) fn thumb(&self) -> Option<&Thumb> {
        match &self.kind {
            AttachmentKind::Image { thumb, .. } => Some(thumb),
            AttachmentKind::File { .. } => None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum DroppedItem {
    Image { name: String, bytes: Vec<u8> },
    File { path: PathBuf, size: u64 },
}

#[derive(Default)]
pub(crate) struct AttachTray {
    pub items: Vec<Attachment>,
    pub error: Option<String>,
    pasted: u32,
    next_id: u64,
}

/// Bubble previews by file path.
#[derive(Default)]
pub(crate) struct ThumbCache(std::cell::RefCell<HashMap<PathBuf, Thumb>>);

/// Removes control characters, path separators, and bidi override/zero-width spoofers from a
/// filename displayed in the UI.
pub(crate) fn sanitize_display_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '/' | '\\'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        "file".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Short uppercase extension tag for document chips (e.g. `MD`, `PDF`, `ZIP`, `FILE`).
pub(crate) fn file_badge(name: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            e.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(4)
                .collect::<String>()
                .to_ascii_uppercase()
        })
        .unwrap_or_default();
    if ext.is_empty() {
        "FILE".to_owned()
    } else {
        ext
    }
}

/// Formats `[file: <abs_path>]`, rejecting paths containing newlines or NUL bytes so a filename
/// cannot forge extra marker lines in the prompt.
pub(crate) fn format_file_marker(path: &Path) -> Result<String, String> {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let text = abs.to_string_lossy();
    if text.contains(['\r', '\n', '\0']) {
        return Err("file path contains unsupported control characters".to_owned());
    }
    Ok(format!("[file: {text}]"))
}

/// Appends `[file: <path>]` lines for every document attachment in `items`.
pub(crate) fn append_file_markers(text: &mut String, items: &[Attachment]) {
    for item in items {
        if let AttachmentKind::File { path } = &item.kind
            && let Ok(marker) = format_file_marker(path)
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&marker);
        }
    }
}

impl AttachTray {
    /// Checks and keeps one image; the error is what the tray shows. The returned id finds the
    /// item again once its preview is decoded.
    pub fn add(&mut self, name: String, bytes: Vec<u8>) -> Result<u64, String> {
        let name = sanitize_display_name(&name);
        if self.items.len() >= MAX_PROMPT_ATTACHMENTS {
            return Err(format!(
                "{name}: at most {MAX_PROMPT_ATTACHMENTS} attachments per message"
            ));
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "{name} is {}: the limit is {}",
                size_label(bytes.len() as u64),
                size_label(MAX_ATTACHMENT_BYTES as u64)
            ));
        }
        if sniff_image(&bytes).is_none() {
            return Err(format!("{name} is not a PNG, JPEG, GIF or WebP image"));
        }
        self.next_id += 1;
        let id = self.next_id;
        let size = bytes.len() as u64;
        self.items.push(Attachment {
            id,
            name,
            size,
            kind: AttachmentKind::Image {
                bytes: Arc::new(bytes),
                thumb: Thumb::Pending,
            },
        });
        self.error = None;
        Ok(id)
    }

    /// Checks and keeps one document/file attachment as a safe path reference.
    pub fn add_file(&mut self, path: PathBuf, size: u64) -> Result<u64, String> {
        let raw_name = path
            .file_name()
            .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
        let name = sanitize_display_name(&raw_name);
        if self.items.len() >= MAX_PROMPT_ATTACHMENTS {
            return Err(format!(
                "{name}: at most {MAX_PROMPT_ATTACHMENTS} attachments per message"
            ));
        }
        if size > MAX_DOCUMENT_BYTES as u64 {
            return Err(format!(
                "{name} is {}: the limit is {}",
                size_label(size),
                size_label(MAX_DOCUMENT_BYTES as u64)
            ));
        }
        format_file_marker(&path).map_err(|e| format!("{name}: {e}"))?;
        let abs = std::path::absolute(&path).unwrap_or(path);
        self.next_id += 1;
        let id = self.next_id;
        self.items.push(Attachment {
            id,
            name,
            size,
            kind: AttachmentKind::File { path: abs },
        });
        self.error = None;
        Ok(id)
    }

    fn set_thumb(&mut self, id: u64, thumb: Thumb) {
        if let Some(Attachment {
            kind: AttachmentKind::Image { thumb: slot, .. },
            ..
        }) = self.items.iter_mut().find(|a| a.id == id)
        {
            *slot = thumb;
        }
    }

    pub fn next_paste_name(&mut self, ext: &str) -> String {
        self.pasted += 1;
        format!("pasted-{}.{ext}", self.pasted)
    }

    pub fn take(&mut self) -> Vec<Attachment> {
        self.error = None;
        std::mem::take(&mut self.items)
    }
}

/// Inspects a dropped or selected path: valid images under the daemon cap return
/// [`DroppedItem::Image`] (uploaded with preview); all other regular files (`.md`, `.pdf`,
/// `.zip`, source files, oversized images, etc.) return [`DroppedItem::File`] as a safe path
/// reference without reading their contents into memory.
pub(crate) fn read_dropped_item(path: &Path) -> Result<DroppedItem, String> {
    let raw_name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let name = sanitize_display_name(&raw_name);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let sym_meta = std::fs::symlink_metadata(path).map_err(|e| format!("{name}: {e}"))?;
    if DROP_EXTS.contains(&ext.as_str())
        && sym_meta.file_type().is_file()
        && sym_meta.len() <= MAX_ATTACHMENT_BYTES as u64
        && let Ok(bytes) = read_capped(path, MAX_ATTACHMENT_BYTES)
        && sniff_image(&bytes).is_some()
    {
        return Ok(DroppedItem::Image { name, bytes });
    }
    let meta = if sym_meta.file_type().is_symlink() {
        std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?
    } else {
        sym_meta
    };
    if !meta.file_type().is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    if meta.len() > MAX_DOCUMENT_BYTES as u64 {
        return Err(format!(
            "{name} is {}: the limit is {}",
            size_label(meta.len()),
            size_label(MAX_DOCUMENT_BYTES as u64)
        ));
    }
    format_file_marker(path).map_err(|e| format!("{name}: {e}"))?;
    Ok(DroppedItem::File {
        path: path.to_path_buf(),
        size: meta.len(),
    })
}

/// The file's bytes, or an error once it holds more than `cap` (it may grow after a size check).
fn read_capped(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(cap as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() > cap {
        return Err(format!("grew past {}", size_label(cap as u64)));
    }
    Ok(bytes)
}

/// Frames in a GIF, counted from its block structure without decoding; `None` when malformed.
fn gif_frames(b: &[u8]) -> Option<usize> {
    let skip_sub_blocks = |mut at: usize| -> Option<usize> {
        loop {
            let len = usize::from(*b.get(at)?);
            at += 1 + len;
            if len == 0 {
                return Some(at);
            }
        }
    };
    let flags = *b.get(10)?;
    let mut at = 13
        + if flags & 0x80 != 0 {
            3 << ((flags & 7) + 1)
        } else {
            0
        };
    let mut frames = 0usize;
    loop {
        match *b.get(at)? {
            0x3B => return Some(frames),
            0x21 => at = skip_sub_blocks(at + 2)?,
            0x2C => {
                frames += 1;
                if frames > MAX_GIF_FRAMES {
                    return Some(frames);
                }
                let local = *b.get(at + 9)?;
                at += 10
                    + if local & 0x80 != 0 {
                        3 << ((local & 7) + 1)
                    } else {
                        0
                    };
                at = skip_sub_blocks(at + 1)?;
            }
            _ => return None,
        }
    }
}

/// A small PNG preview of `bytes`: the header is checked for size (and a GIF for its frame
/// count) before anything is decoded, decoding runs under allocation limits, and only the
/// first frame is kept.
pub(crate) fn make_thumb(bytes: &[u8]) -> Result<Vec<u8>, String> {
    use image::{ImageFormat as F, ImageReader, Limits};
    let format = image::guess_format(bytes).map_err(|e| e.to_string())?;
    if !matches!(format, F::Png | F::Jpeg | F::Gif | F::WebP) {
        return Err("not a PNG, JPEG, GIF or WebP image".into());
    }
    if format == F::Gif {
        match gif_frames(bytes) {
            Some(n) if (1..=MAX_GIF_FRAMES).contains(&n) => {}
            Some(n) => return Err(format!("{n} GIF frames")),
            None => return Err("malformed GIF".into()),
        }
    }
    let reader = || {
        let mut r = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        limits.max_alloc = Some(MAX_DECODE_ALLOC);
        r.limits(limits);
        r
    };
    let (w, h) = reader().into_dimensions().map_err(|e| e.to_string())?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(format!("{w}x{h} is too large to preview"));
    }
    let mut frame = reader().decode().map_err(|e| e.to_string())?;
    if w > PREVIEW_PX || h > PREVIEW_PX {
        frame = frame.thumbnail(PREVIEW_PX, PREVIEW_PX);
    }
    let mut out = Vec::new();
    frame
        .write_to(&mut Cursor::new(&mut out), F::Png)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn to_thumb(made: Result<Vec<u8>, String>) -> Thumb {
    match made {
        Ok(png) => Thumb::Ready(Arc::new(gpui::Image::from_bytes(ImageFormat::Png, png))),
        Err(_) => Thumb::Failed,
    }
}

pub(crate) fn size_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024. * 1024.))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Lowercased components of a local absolute path; `None` for UNC, device and relative paths
/// or any `.`/`..`. Never touches the filesystem.
fn local_components(p: &Path) -> Option<Vec<String>> {
    if has_dot_segment(p.to_str()?) {
        return None;
    }
    let mut out = Vec::new();
    let mut comps = p.components();
    if cfg!(windows) {
        match comps.next()? {
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => {
                    out.push(format!("{}:", char::from(d).to_ascii_lowercase()));
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    if comps.next()? != Component::RootDir {
        return None;
    }
    for c in comps {
        match c {
            Component::Normal(s) => out.push(s.to_str()?.to_lowercase()),
            _ => return None,
        }
    }
    Some(out)
}

/// `Path::components` drops inner `.` segments, so the text is checked as well.
fn has_dot_segment(raw: &str) -> bool {
    raw.split(['\\', '/']).any(|seg| seg == "." || seg == "..")
}

fn is_attachment_file_name(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    let hex = stem.strip_prefix("att_").unwrap_or("");
    hex.len() == 32
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && matches!(ext, "png" | "jpg" | "gif" | "webp")
}

/// The path to preview, when `path` names an `att_<32 hex>.<ext>` file directly in
/// `<data_dir>/mux-attachments/<tab_id>` on a local disk. Paths are compared as text only.
pub(crate) fn preview_path(path: &str, data_dir: &Path, tab_id: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    if has_dot_segment(path) {
        return None;
    }
    let name = p.file_name()?.to_str()?;
    if !is_attachment_file_name(name) {
        return None;
    }
    let want = local_components(&data_dir.join("mux-attachments").join(tab_id))?;
    let have = local_components(p.parent()?)?;
    (have == want).then(|| p.to_path_buf())
}

impl Desk {
    pub(crate) fn attach_supported(&self) -> bool {
        match self.backend {
            Backend::Mock => true,
            Backend::Live(_) => self.store.caps.has(CAP_ATTACHMENTS),
        }
    }

    fn refuse_attach(&mut self, cx: &mut Context<Self>) -> bool {
        if self.attach_supported() {
            return false;
        }
        self.show_toast(
            "this hrn daemon cannot take images: update hrn to attach them".into(),
            cx,
        );
        true
    }

    fn after_add_image(&mut self, added: Result<u64, String>, cx: &mut Context<Self>) {
        match added {
            Ok(id) => {
                let Some(Attachment {
                    kind: AttachmentKind::Image { bytes, .. },
                    ..
                }) = self.attach.items.iter().find(|a| a.id == id)
                else {
                    return;
                };
                let bytes = bytes.clone();
                let task = cx
                    .background_executor()
                    .spawn(async move { make_thumb(&bytes) });
                cx.spawn(async move |this, cx| {
                    let thumb = to_thumb(task.await);
                    let _ = this.update(cx, |desk, cx| {
                        desk.attach.set_thumb(id, thumb);
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(e) => self.attach.error = Some(e),
        }
    }

    pub(crate) fn paste_image(&mut self, image: &gpui::Image, cx: &mut Context<Self>) {
        if self.refuse_attach(cx) {
            return;
        }
        let ext = match sniff_image(&image.bytes) {
            Some((_, ext)) => ext,
            None => "img",
        };
        let name = self.attach.next_paste_name(ext);
        let added = self.attach.add(name, image.bytes.clone());
        self.after_add_image(added, cx);
        cx.notify();
    }

    pub(crate) fn drop_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        for path in paths {
            match read_dropped_item(path) {
                Ok(DroppedItem::Image { name, bytes }) => {
                    if self.attach_supported() {
                        let added = self.attach.add(name, bytes);
                        self.after_add_image(added, cx);
                    } else if let Err(e) = self.attach.add_file(path.clone(), bytes.len() as u64) {
                        self.attach.error = Some(e);
                    }
                }
                Ok(DroppedItem::File { path, size }) => {
                    if let Err(e) = self.attach.add_file(path, size) {
                        self.attach.error = Some(e);
                    }
                }
                Err(e) => self.attach.error = Some(e),
            }
        }
        cx.notify();
    }

    /// Opens the native file picker and routes selected images/documents through [`drop_paths`].
    pub(crate) fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files or images".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |desk, cx| {
                desk.drop_paths(&paths, cx);
            });
        })
        .detach();
    }

    /// Uploads each image to `target`, appends `[file: <path>]` lines for any documents, then
    /// sends the prompt with the uploaded image ids. A send never waits in the desk's own queue:
    /// the daemon queues structured tabs, and PTY tabs take type-ahead.
    pub(crate) fn send_with_attachments(
        &mut self,
        target: &TabDto,
        mut text: String,
        notify: Option<String>,
        steer: bool,
        items: Vec<Attachment>,
    ) {
        append_file_markers(&mut text, &items);
        let images: Vec<(String, Arc<Vec<u8>>)> = items
            .into_iter()
            .filter_map(|item| match item.kind {
                AttachmentKind::Image { bytes, .. } => Some((item.name, bytes)),
                AttachmentKind::File { .. } => None,
            })
            .collect();
        match &self.backend {
            Backend::Live(client) => {
                let client = client.clone();
                let msg_id = format!("desk-{}", now_ms());
                let label = format!("prompt -> {}", target.title);
                let target_id = target.id.clone();
                streams::spawn_action(label, self.emit.clone(), move || {
                    let mut ids = Vec::with_capacity(images.len());
                    for (name, bytes) in &images {
                        let stored = client
                            .upload_attachment(&target_id, bytes)
                            .map_err(|e| format!("{name}: {e}"))?;
                        ids.push(stored.id);
                    }
                    client
                        .send_prompt_with(&target_id, &text, notify, msg_id, steer, ids)
                        .map_err(|e| e.to_string())
                });
            }
            Backend::Mock => {
                let dir = self
                    .mock_dir
                    .clone()
                    .unwrap_or_else(std::env::temp_dir)
                    .join("mux-attachments")
                    .join(&target.id);
                let mut marked = text;
                if !images.is_empty() && std::fs::create_dir_all(&dir).is_ok() {
                    for (i, (_, bytes)) in images.iter().enumerate() {
                        let ext = sniff_image(bytes).map_or("png", |(_, ext)| ext);
                        let id = (u128::from(now_ms()) << 16) | i as u128;
                        let path = dir.join(format!("att_{id:032x}.{ext}"));
                        if std::fs::write(&path, bytes.as_slice()).is_ok() {
                            if !marked.is_empty() {
                                marked.push('\n');
                            }
                            marked.push_str(&format!("[image: {}]", path.display()));
                        }
                    }
                }
                self.mock_prompt(&target.id, &marked);
            }
        }
    }

    pub(crate) fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attach.items.len() {
            self.attach.items.remove(index);
        }
        self.attach.error = None;
        cx.notify();
    }

    /// The row of pending images and documents above the composer text, and the last error.
    pub(crate) fn attach_tray(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.attach.items.is_empty() && self.attach.error.is_none() {
            return None;
        }
        let mut row = div().flex().flex_wrap().gap(px(CHIP_GAP));
        for (i, a) in self.attach.items.iter().enumerate() {
            let leading = match &a.kind {
                AttachmentKind::Image { thumb, .. } => div()
                    .size(px(THUMB))
                    .flex_shrink_0()
                    .rounded(px(7.))
                    .overflow_hidden()
                    .bg(tone(0.08))
                    .when_some(ready(thumb), |d, image| {
                        d.child(img(image).size(px(THUMB)).object_fit(ObjectFit::Cover))
                    }),
                AttachmentKind::File { .. } => {
                    let badge = file_badge(&a.name);
                    div()
                        .size(px(THUMB))
                        .flex_shrink_0()
                        .rounded(px(7.))
                        .bg(tone(0.08))
                        .border_1()
                        .border_color(tone(0.08))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(2.))
                        .child(crate::icons::glyph("\u{E8A5}", 14.).text_color(ink(W3)))
                        .child(mono(8.5, W4).child(badge))
                }
            };
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .w(px(CHIP_W))
                    .h(px(CHIP_H))
                    .pl(px(4.))
                    .pr(px(6.))
                    .rounded(px(10.))
                    .bg(tone(0.05))
                    .border_1()
                    .border_color(tone(0.08))
                    .child(leading)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(crate::theme::spx(12.))
                                    .text_color(ink(W2))
                                    .child(a.name.clone()),
                            )
                            .child(mono(10.5, W4).child(size_label(a.size))),
                    )
                    .child(
                        div()
                            .id(("attach-remove", i))
                            .size(px(20.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|d| d.bg(tone(0.1)))
                            .on_click(cx.listener(move |desk, _: &ClickEvent, _, cx| {
                                desk.remove_attachment(i, cx);
                            }))
                            .child(crate::icons::glyph("\u{E711}", 9.).text_color(ink(W4))),
                    ),
            );
        }
        Some(
            div()
                .px(px(TRAY_PAD_X))
                .flex()
                .flex_col()
                .gap(px(6.))
                .when(!self.attach.items.is_empty(), |d| d.child(row))
                .when_some(self.attach.error.clone(), |d, e| {
                    d.child(
                        div()
                            .px(px(4.))
                            .text_size(crate::theme::spx(11.5))
                            .text_color(fail(0.95))
                            .child(e),
                    )
                }),
        )
    }

    /// How much taller the composer is with the tray in it, for a composer `width` wide.
    pub(crate) fn attach_tray_height(&self, width: f32) -> f32 {
        tray_height(self.attach.items.len(), self.attach.error.is_some(), width)
    }

    /// Where the selected tab's attachment previews may come from: the local daemon's data
    /// directory, or the mock's scratch directory.
    fn preview_root(&self) -> Option<PathBuf> {
        match &self.backend {
            Backend::Live(_) => self.attach_root.clone(),
            Backend::Mock => self.mock_dir.clone().or_else(|| Some(std::env::temp_dir())),
        }
    }

    /// Thumbnails of the images a prompt carried, for files that pass [`preview_path`].
    /// Each is read (capped) and decoded off the UI thread once; a box stands in until then.
    pub(crate) fn bubble_images(&self, paths: &[String], cx: &mut Context<Self>) -> Option<Div> {
        let root = self.preview_root()?;
        let tab = self.selected.as_deref()?;
        let shown: Vec<PathBuf> = paths
            .iter()
            .filter_map(|p| preview_path(p, &root, tab))
            .collect();
        if shown.is_empty() {
            return None;
        }
        let mut row = div().flex().flex_wrap().gap(px(8.));
        for path in shown {
            let thumb = self.thumbs.get_or_load(path, cx);
            let frame = div()
                .h(px(BUBBLE_THUMB))
                .min_w(px(BUBBLE_THUMB))
                .max_w(px(BUBBLE_THUMB * 2.))
                .rounded(px(8.))
                .overflow_hidden()
                .border_1()
                .border_color(tone(0.08))
                .bg(tone(0.05));
            row = row.child(match ready(&thumb) {
                Some(image) => frame.child(
                    img(image)
                        .h(px(BUBBLE_THUMB))
                        .max_w(px(BUBBLE_THUMB * 2.))
                        .object_fit(ObjectFit::Contain),
                ),
                None => frame.w(px(BUBBLE_THUMB)),
            });
        }
        Some(row)
    }

    /// Compact chips for `[file: <path>]` documents carried by a user turn.
    pub(crate) fn bubble_files(&self, paths: &[String]) -> Option<Div> {
        if paths.is_empty() {
            return None;
        }
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for raw in paths {
            let p = Path::new(raw);
            let raw_name = p
                .file_name()
                .map_or_else(|| raw.clone(), |n| n.to_string_lossy().into_owned());
            let name = sanitize_display_name(&raw_name);
            let badge = file_badge(&name);
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .max_w(px(260.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .bg(tone(0.06))
                    .border_1()
                    .border_color(tone(0.1))
                    .child(crate::icons::glyph("\u{E8A5}", 11.).text_color(ink(W3)))
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(crate::theme::spx(12.))
                            .text_color(ink(W2))
                            .child(name),
                    )
                    .child(mono(9.5, W4).flex_shrink_0().child(badge)),
            );
        }
        Some(row)
    }
}

fn ready(thumb: &Thumb) -> Option<Arc<gpui::Image>> {
    match thumb {
        Thumb::Ready(image) => Some(image.clone()),
        Thumb::Pending | Thumb::Failed => None,
    }
}

impl ThumbCache {
    fn get_or_load(&self, path: PathBuf, cx: &mut Context<Desk>) -> Thumb {
        if let Some(thumb) = self.0.borrow().get(&path) {
            return thumb.clone();
        }
        self.0.borrow_mut().insert(path.clone(), Thumb::Pending);
        let read = path.clone();
        let task = cx.background_executor().spawn(async move {
            read_capped(&read, MAX_ATTACHMENT_BYTES).and_then(|bytes| make_thumb(&bytes))
        });
        cx.spawn(async move |this, cx| {
            let thumb = to_thumb(task.await);
            let _ = this.update(cx, |desk, cx| {
                desk.thumbs.0.borrow_mut().insert(path, thumb);
                cx.notify();
            });
        })
        .detach();
        Thumb::Pending
    }
}

/// Chip rows plus the error line, the gaps between them and the composer's 8 px gap.
pub(crate) fn tray_height(items: usize, error: bool, width: f32) -> f32 {
    if items == 0 && !error {
        return 0.;
    }
    let per_row =
        (((width - 2. * TRAY_PAD_X + CHIP_GAP) / (CHIP_W + CHIP_GAP)).floor() as usize).max(1);
    let rows = items.div_ceil(per_row);
    let mut h = rows as f32 * CHIP_H + rows.saturating_sub(1) as f32 * CHIP_GAP;
    if error {
        h += ERROR_LINE + if rows > 0 { 6. } else { 0. };
    }
    h + 8.
}

pub(crate) fn on_drop_listener(
    cx: &mut Context<Desk>,
) -> impl Fn(&ExternalPaths, &mut gpui::Window, &mut gpui::App) + 'static {
    cx.listener(|desk, paths: &ExternalPaths, _, cx| desk.drop_paths(paths.paths(), cx))
}

/// A real 3x2 PNG.
#[cfg(test)]
pub(crate) const PNG_3X2: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x02, 0x08, 0x02, 0x00, 0x00, 0x00, 0x12, 0x16, 0xF1,
    0x4D, 0x00, 0x00, 0x00, 0x14, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x3C, 0x21, 0x27, 0xC7,
    0x00, 0x06, 0x4C, 0x10, 0x8A, 0x81, 0x81, 0x01, 0x00, 0x13, 0x2E, 0x01, 0x08, 0xCE, 0x20, 0xB4,
    0x58, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = PNG_3X2;

    /// A GIF whose logical screen is `side` square, with `frames` 1x1 frames.
    fn gif(side: u16, frames: usize) -> Vec<u8> {
        let mut g = b"GIF89a".to_vec();
        g.extend_from_slice(&side.to_le_bytes());
        g.extend_from_slice(&side.to_le_bytes());
        g.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
        for _ in 0..frames {
            g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0]);
        }
        g.push(0x3B);
        g
    }

    #[test]
    fn tray_takes_images_and_refuses_the_rest_with_a_reason() {
        let mut tray = AttachTray::default();
        let a = tray.add("a.png".into(), PNG.to_vec()).expect("png");
        let b = tray
            .add("b.jpg".into(), b"\xFF\xD8\xFF\xE0".to_vec())
            .expect("jpeg");
        assert_ne!(a, b);
        assert!(matches!(tray.items[0].thumb(), Some(Thumb::Pending)));
        let err = tray
            .add("notes.png".into(), b"hello".to_vec())
            .expect_err("text");
        assert!(err.contains("not a PNG"), "{err}");
        let mut big = PNG.to_vec();
        big.resize(MAX_ATTACHMENT_BYTES + 1, 0);
        let err = tray.add("huge.png".into(), big).expect_err("big");
        assert!(err.contains("the limit is 10.0 MB"), "{err}");
        assert_eq!(tray.items.len(), 2);
        for _ in 2..MAX_PROMPT_ATTACHMENTS {
            tray.add("x.png".into(), PNG.to_vec()).expect("under cap");
        }
        assert!(tray.add("x.png".into(), PNG.to_vec()).is_err());
        assert_eq!(tray.take().len(), MAX_PROMPT_ATTACHMENTS);
        assert!(tray.items.is_empty());
    }

    #[test]
    fn dropped_files_accept_documents_and_images_and_reject_dirs() {
        let dir = std::env::temp_dir().join(format!("desk-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let ok = dir.join("shot.PNG");
        std::fs::write(&ok, PNG).expect("write");
        match read_dropped_item(&ok).expect("png") {
            DroppedItem::Image { name, bytes } => {
                assert_eq!((name.as_str(), bytes.as_slice()), ("shot.PNG", PNG));
            }
            DroppedItem::File { .. } => panic!("expected image"),
        }

        for (fname, content) in [
            ("notes.md", &b"# title\nbody"[..]),
            ("spec.pdf", &b"%PDF-1.7\n"[..]),
            ("bundle.zip", &b"PK\x03\x04"[..]),
            ("readme.txt", &b"hello"[..]),
        ] {
            let p = dir.join(fname);
            std::fs::write(&p, content).expect("write doc");
            match read_dropped_item(&p).expect(fname) {
                DroppedItem::File { path, size } => {
                    assert_eq!(path, p);
                    assert_eq!(size, content.len() as u64);
                }
                DroppedItem::Image { .. } => panic!("expected file for {fname}"),
            }
        }

        let fake_png = dir.join("broken.png");
        std::fs::write(&fake_png, b"not really an image").expect("write");
        assert!(matches!(
            read_dropped_item(&fake_png).expect("falls back to file"),
            DroppedItem::File { .. }
        ));

        let sub = dir.join("folder.png");
        std::fs::create_dir_all(&sub).expect("mkdir");
        assert!(read_dropped_item(&sub).is_err());

        let doc_dir = dir.join("docs");
        std::fs::create_dir_all(&doc_dir).expect("mkdir");
        assert!(read_dropped_item(&doc_dir).is_err());

        assert!(read_dropped_item(&dir.join("missing.pdf")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tray_accepts_documents_sanitizes_names_and_enforces_caps() {
        let mut tray = AttachTray::default();
        let md = PathBuf::from(if cfg!(windows) {
            r"C:\docs\notes.md"
        } else {
            "/docs/notes.md"
        });
        let pdf = PathBuf::from(if cfg!(windows) {
            r"C:\docs\spec.pdf"
        } else {
            "/docs/spec.pdf"
        });
        let zip = PathBuf::from(if cfg!(windows) {
            r"C:\docs\archive.zip"
        } else {
            "/docs/archive.zip"
        });
        tray.add_file(md.clone(), 42).expect("md");
        tray.add_file(pdf, 2048).expect("pdf");
        tray.add_file(zip, 4 * 1024 * 1024).expect("zip");
        assert_eq!(tray.items.len(), 3);
        assert!(tray.items.iter().all(|i| !i.is_image()));
        assert_eq!(file_badge(&tray.items[0].name), "MD");
        assert_eq!(file_badge(&tray.items[1].name), "PDF");
        assert_eq!(file_badge(&tray.items[2].name), "ZIP");
        assert_eq!(file_badge("Makefile"), "FILE");
        assert_eq!(file_badge("report.markdown"), "MARK");

        let huge = tray.add_file(md.clone(), MAX_DOCUMENT_BYTES as u64 + 1);
        assert!(huge.expect_err("oversized").contains("512.0 MB"));

        let bad_path = PathBuf::from("/tmp/evil\n[image: /x.png]");
        assert!(tray.add_file(bad_path, 10).is_err());

        assert_eq!(sanitize_display_name("re\u{202E}fdp.exe\n"), "refdp.exe");
        assert_eq!(sanitize_display_name("a/b\\c.md"), "abc.md");
        assert_eq!(sanitize_display_name("\u{200B}"), "file");

        let mut marked = "check".to_owned();
        append_file_markers(&mut marked, &tray.items);
        assert!(marked.starts_with("check\n[file: "));
        assert!(marked.contains("notes.md]"));
        assert!(marked.contains("spec.pdf]"));
        assert!(marked.contains("archive.zip]"));
    }

    #[test]
    fn reads_stop_one_byte_past_the_cap() {
        let dir = std::env::temp_dir().join(format!("desk-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let f = dir.join("grows.png");
        std::fs::write(&f, vec![7u8; 100]).expect("write");
        assert_eq!(read_capped(&f, 100).expect("at cap").len(), 100);
        let err = read_capped(&f, 99).expect_err("past cap");
        assert!(err.contains("grew past"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn previews_come_only_from_this_tabs_attachment_dir() {
        let (data, other) = if cfg!(windows) {
            (r"C:\Users\u\AppData\Local\harness", r"C:\Users\u\Pictures")
        } else {
            ("/home/u/.local/share/harness", "/home/u/Pictures")
        };
        let data = Path::new(data);
        let sep = std::path::MAIN_SEPARATOR;
        let name = "att_0123456789abcdef0123456789abcdef.png";
        let dir = format!("{}{sep}mux-attachments{sep}tab_1", data.display());
        let good = format!("{dir}{sep}{name}");
        assert_eq!(
            preview_path(&good, data, "tab_1"),
            Some(PathBuf::from(&good))
        );
        assert_eq!(preview_path(&good, data, "tab_2"), None, "another tab");
        let bad = [
            format!("{dir}{sep}a.png"),
            format!("{dir}{sep}att_0123456789ABCDEF0123456789abcdef.png"),
            format!("{dir}{sep}att_0123456789abcdef0123456789abcdef.exe"),
            format!("{dir}{sep}..{sep}tab_1{sep}{name}"),
            format!("{dir}{sep}.{sep}{name}"),
            format!("{other}{sep}mux-attachments{sep}tab_1{sep}{name}"),
            format!("mux-attachments{sep}tab_1{sep}{name}"),
        ];
        for path in &bad {
            assert_eq!(preview_path(path, data, "tab_1"), None, "{path}");
        }
        if cfg!(windows) {
            for unc in [
                format!(r"\\attacker\share\mux-attachments\tab_1\{name}"),
                format!(r"\\attacker@SSL\DavWWWRoot\mux-attachments\tab_1\{name}"),
                format!(r"\\?\UNC\attacker\s\mux-attachments\tab_1\{name}"),
                format!(r"\\.\C:\Users\u\AppData\Local\harness\mux-attachments\tab_1\{name}"),
            ] {
                assert_eq!(preview_path(&unc, data, "tab_1"), None, "{unc}");
                assert_eq!(preview_path(&good, Path::new(&unc), "tab_1"), None);
            }
            let verbatim = format!(r"\\?\{good}");
            assert!(preview_path(&verbatim, data, "tab_1").is_some());
            let upper = good.to_uppercase().replace(&name.to_uppercase(), name);
            assert!(
                preview_path(&upper, data, "tab_1").is_some(),
                "case-insensitive dir"
            );
        }
    }

    #[test]
    fn thumbs_are_small_single_frame_pngs() {
        let png = make_thumb(PNG).expect("png");
        assert!(png.starts_with(b"\x89PNG"));
        let small = make_thumb(&gif(16, 3)).expect("gif");
        let decoded = image::load_from_memory(&small).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), (16, 16));
        assert!(
            make_thumb(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").is_err(),
            "truncated"
        );
        assert!(make_thumb(b"hello").is_err());
    }

    #[test]
    fn gif_bombs_are_refused_from_the_header() {
        let bomb = gif(8192, 40);
        assert!(bomb.len() < 700);
        let err = make_thumb(&bomb).expect_err("8192x8192");
        assert!(err.contains("too large"), "{err}");
        assert_eq!(gif_frames(&gif(64, 3)), Some(3));
        let err = make_thumb(&gif(4, MAX_GIF_FRAMES + 1)).expect_err("frames");
        assert!(err.contains("GIF frames"), "{err}");
        assert!(make_thumb(&gif(9000, 1)).is_err(), "side over the limit");
        let mut cut = gif(16, 2);
        cut.truncate(cut.len() - 4);
        assert_eq!(gif_frames(&cut), None);
    }

    #[test]
    fn tray_height_counts_wrapped_rows_and_the_error_line() {
        assert_eq!(tray_height(0, false, 900.), 0.);
        let one = tray_height(1, false, 900.);
        assert_eq!(one, CHIP_H + 8.);
        assert_eq!(tray_height(3, false, 900.), one, "three chips fit one row");
        assert_eq!(tray_height(4, false, 900.), 2. * CHIP_H + CHIP_GAP + 8.);
        assert_eq!(tray_height(2, false, 200.), 2. * CHIP_H + CHIP_GAP + 8.);
        assert_eq!(tray_height(1, true, 900.), one + ERROR_LINE + 6.);
        assert_eq!(tray_height(0, true, 900.), ERROR_LINE + 8.);
    }

    #[test]
    fn sizes_read_in_kb_and_mb() {
        assert_eq!(size_label(1), "1 KB");
        assert_eq!(size_label(2048), "2 KB");
        assert_eq!(size_label(3 * 1024 * 1024 / 2), "1.5 MB");
    }
}
