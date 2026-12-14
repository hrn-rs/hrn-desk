//! Images waiting in the composer. Ctrl+V and file drops add them; sending uploads each one to
//! the tab and passes the ids with the prompt.

use gpui::prelude::*;
use gpui::{ClickEvent, Context, Div, ExternalPaths, ImageFormat, ObjectFit, div, img, px};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hrn_desk_core::protocol::{
    CAP_ATTACHMENTS, MAX_ATTACHMENT_BYTES, MAX_PROMPT_ATTACHMENTS, TabDto, sniff_image,
};
use hrn_desk_core::streams;

use crate::desk::{Backend, Desk, now_ms};
use crate::theme::{ICONS, W2, W4, fail, ink, mono, tone};

pub(crate) const DROP_EXTS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];
const THUMB: f32 = 44.;
const CHIP_W: f32 = 236.;
const CHIP_H: f32 = THUMB + 8.;
const CHIP_GAP: f32 = 8.;
const TRAY_PAD_X: f32 = 14.;
const ERROR_LINE: f32 = 17.;
const BUBBLE_THUMB: f32 = 96.;

#[derive(Clone)]
pub(crate) struct Attachment {
    pub name: String,
    pub bytes: Arc<Vec<u8>>,
    pub image: Arc<gpui::Image>,
}

#[derive(Default)]
pub(crate) struct AttachTray {
    pub items: Vec<Attachment>,
    pub error: Option<String>,
    pasted: u32,
}

impl AttachTray {
    /// Checks and keeps one image; the error is what the tray shows.
    pub fn add(&mut self, name: String, bytes: Vec<u8>) -> Result<(), String> {
        if self.items.len() >= MAX_PROMPT_ATTACHMENTS {
            return Err(format!(
                "{name}: at most {MAX_PROMPT_ATTACHMENTS} images per message"
            ));
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "{name} is {}: the limit is {}",
                size_label(bytes.len() as u64),
                size_label(MAX_ATTACHMENT_BYTES as u64)
            ));
        }
        let Some((mime, _)) = sniff_image(&bytes) else {
            return Err(format!("{name} is not a PNG, JPEG, GIF or WebP image"));
        };
        let format = ImageFormat::from_mime_type(mime).unwrap_or(ImageFormat::Png);
        let image = Arc::new(gpui::Image::from_bytes(format, bytes.clone()));
        self.items.push(Attachment {
            name,
            bytes: Arc::new(bytes),
            image,
        });
        self.error = None;
        Ok(())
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

/// Reads a dropped file: a regular file (no link) with an image extension, under the size cap.
pub(crate) fn read_dropped(path: &Path) -> Result<(String, Vec<u8>), String> {
    let name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !DROP_EXTS.contains(&ext.as_str()) {
        return Err(format!("{name} is not a PNG, JPEG, GIF or WebP image"));
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{name}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "{name} is {}: the limit is {}",
            size_label(meta.len()),
            size_label(MAX_ATTACHMENT_BYTES as u64)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    Ok((name, bytes))
}

pub(crate) fn size_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024. * 1024.))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Only files the daemon stored get a preview; anything else in a prompt stays text.
pub(crate) fn previewable(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && p.components().any(|c| c.as_os_str() == "mux-attachments")
        && p.extension()
            .is_some_and(|e| DROP_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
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

    pub(crate) fn paste_image(&mut self, image: &gpui::Image, cx: &mut Context<Self>) {
        if self.refuse_attach(cx) {
            return;
        }
        let ext = match sniff_image(&image.bytes) {
            Some((_, ext)) => ext,
            None => "img",
        };
        let name = self.attach.next_paste_name(ext);
        if let Err(e) = self.attach.add(name, image.bytes.clone()) {
            self.attach.error = Some(e);
        }
        cx.notify();
    }

    pub(crate) fn drop_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.refuse_attach(cx) {
            return;
        }
        for path in paths {
            let added = read_dropped(path).and_then(|(name, bytes)| self.attach.add(name, bytes));
            if let Err(e) = added {
                self.attach.error = Some(e);
            }
        }
        cx.notify();
    }

    /// Uploads each image to `target`, then sends the prompt with their ids. A send never
    /// waits in the desk's own queue: the daemon queues structured tabs, and PTY tabs take
    /// type-ahead.
    pub(crate) fn send_with_attachments(
        &mut self,
        target: &TabDto,
        text: String,
        notify: Option<String>,
        steer: bool,
        items: Vec<Attachment>,
    ) {
        match &self.backend {
            Backend::Live(client) => {
                let client = client.clone();
                let msg_id = format!("desk-{}", now_ms());
                let label = format!("prompt -> {}", target.title);
                let target_id = target.id.clone();
                streams::spawn_action(label, self.emit.clone(), move || {
                    let mut ids = Vec::with_capacity(items.len());
                    for item in &items {
                        let stored = client
                            .upload_attachment(&target_id, &item.bytes)
                            .map_err(|e| format!("{}: {e}", item.name))?;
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
                    .join("mock");
                let mut marked = text;
                if std::fs::create_dir_all(&dir).is_ok() {
                    for (i, item) in items.iter().enumerate() {
                        let ext = sniff_image(&item.bytes).map_or("png", |(_, ext)| ext);
                        let path = dir.join(format!("att_{}_{i}.{ext}", now_ms()));
                        if std::fs::write(&path, item.bytes.as_slice()).is_ok() {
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

    /// The row of pending images above the composer text, and the last error.
    pub(crate) fn attach_tray(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.attach.items.is_empty() && self.attach.error.is_none() {
            return None;
        }
        let mut row = div().flex().flex_wrap().gap(px(CHIP_GAP));
        for (i, a) in self.attach.items.iter().enumerate() {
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
                    .child(
                        div()
                            .size(px(THUMB))
                            .flex_shrink_0()
                            .rounded(px(7.))
                            .overflow_hidden()
                            .bg(tone(0.08))
                            .child(
                                img(a.image.clone())
                                    .size(px(THUMB))
                                    .object_fit(ObjectFit::Cover),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(ink(W2))
                                    .child(a.name.clone()),
                            )
                            .child(mono(10.5, W4).child(size_label(a.bytes.len() as u64))),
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
                            .child(
                                div()
                                    .font_family(ICONS)
                                    .text_size(px(9.))
                                    .text_color(ink(W4))
                                    .child("\u{E711}"),
                            ),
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
                            .text_size(px(11.5))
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

    /// Thumbnails of the images a prompt carried.
    pub(crate) fn bubble_images(&self, paths: &[String]) -> Option<Div> {
        let shown: Vec<&String> = paths.iter().filter(|p| previewable(p)).collect();
        if shown.is_empty() {
            return None;
        }
        let mut row = div().flex().flex_wrap().gap(px(8.));
        for path in shown {
            row = row.child(
                img(PathBuf::from(path))
                    .h(px(BUBBLE_THUMB))
                    .max_w(px(BUBBLE_THUMB * 2.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(tone(0.08))
                    .object_fit(ObjectFit::Contain),
            );
        }
        Some(row)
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

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn tray_takes_images_and_refuses_the_rest_with_a_reason() {
        let mut tray = AttachTray::default();
        tray.add("a.png".into(), PNG.to_vec()).expect("png");
        tray.add("b.jpg".into(), b"\xFF\xD8\xFF\xE0".to_vec())
            .expect("jpeg");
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
    fn dropped_files_need_an_image_extension_and_a_regular_file() {
        let dir = std::env::temp_dir().join(format!("desk-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let ok = dir.join("shot.PNG");
        std::fs::write(&ok, PNG).expect("write");
        let (name, bytes) = read_dropped(&ok).expect("png");
        assert_eq!((name.as_str(), bytes.as_slice()), ("shot.PNG", PNG));
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, "x").expect("write");
        assert!(read_dropped(&txt).is_err());
        let sub = dir.join("folder.png");
        std::fs::create_dir_all(&sub).expect("mkdir");
        assert!(read_dropped(&sub).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_daemon_attachment_files_get_a_preview() {
        let base = if cfg!(windows) { "C:\\d" } else { "/d" };
        let sep = std::path::MAIN_SEPARATOR;
        let good = format!("{base}{sep}mux-attachments{sep}tab_1{sep}att_0.png");
        assert!(previewable(&good));
        assert!(!previewable(&format!("{base}{sep}secrets{sep}a.png")));
        assert!(!previewable(&format!(
            "{base}{sep}mux-attachments{sep}a.exe"
        )));
        assert!(!previewable("mux-attachments/a.png"));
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
