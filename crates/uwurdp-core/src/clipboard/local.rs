//! This computer's clipboard, as the worker needs it: behind a trait, so the
//! worker's logic is tested against a fake one.
//!
//! `arboard` does the work on every platform (text, HTML, pictures, file
//! lists: `CF_HDROP` on Windows, file URLs on macOS, `text/uri-list` on
//! Linux). What it lacks is a cheap way to see that anything changed; Windows
//! and macOS keep a counter for exactly that, read here without opening the
//! clipboard. Linux has none, so there the worker compares contents.
//!
//! Every session has a worker of its own, but they all share this computer's
//! one clipboard, so each access holds [`ONE_AT_A_TIME`]. On Windows that is
//! what keeps the process alive: arboard opens the clipboard without a
//! window, which doesn't keep a second thread of the same process out, and
//! two threads inside `GetClipboardData` at once corrupt the heap through
//! user32's cache of the handles it hands out (0xc0000374 with two or more
//! sessions open, every crash dump with a second worker in `GlobalSize`).

use super::formats::Rgba;
use parking_lot::Mutex;
use std::path::PathBuf;
use tracing::warn;

/// Held for every call into arboard, by every session's worker. Holds the
/// hash of the last text any session put on the clipboard, which came from a
/// server and so must never be read back as a list of files to offer.
static ONE_AT_A_TIME: Mutex<Option<u64>> = Mutex::new(None);

pub(crate) trait LocalClipboard {
    /// A number that changes whenever anything puts something on the
    /// clipboard, if the platform has one (`GetClipboardSequenceNumber`,
    /// `NSPasteboard.changeCount`). Must be cheap: it's read four times a
    /// second.
    fn change_token(&mut self) -> Option<u64> {
        None
    }
    /// The files and folders on the clipboard, if that is what it holds.
    fn files(&mut self) -> Option<Vec<PathBuf>>;
    fn text(&mut self) -> Option<String>;
    fn html(&mut self) -> Option<String>;
    fn image(&mut self) -> Option<Rgba>;
    /// Text, with an HTML version of it when there is one.
    fn set_text(&mut self, text: &str, html: Option<&str>) -> Result<(), String>;
    fn set_image(&mut self, image: Rgba) -> Result<(), String>;
    fn set_files(&mut self, files: &[PathBuf]) -> Result<(), String>;
}

pub(crate) struct Arboard(arboard::Clipboard);

pub(crate) fn open_system_clipboard() -> Option<Box<dyn LocalClipboard>> {
    let _one = ONE_AT_A_TIME.lock();
    match arboard::Clipboard::new() {
        Ok(clipboard) => Some(Box::new(Arboard(clipboard))),
        Err(e) => {
            warn!(error = %e, "local clipboard unavailable; clipboard sharing is off");
            None
        }
    }
}

impl LocalClipboard for Arboard {
    #[cfg(windows)]
    fn change_token(&mut self) -> Option<u64> {
        // SAFETY: no arguments, no preconditions; it never opens the clipboard.
        let n = unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        // Zero means the caller has no access (another desktop); fall back
        // to comparing contents then.
        (n != 0).then_some(u64::from(n))
    }

    #[cfg(target_os = "macos")]
    fn change_token(&mut self) -> Option<u64> {
        let count = objc2_app_kit::NSPasteboard::generalPasteboard().changeCount();
        Some(count as u64)
    }

    fn files(&mut self) -> Option<Vec<PathBuf>> {
        let written = ONE_AT_A_TIME.lock();
        let files = match self.0.get().file_list() {
            Ok(files) => files,
            // GTK3 file managers (Nautilus up to 42, Nemo, Caja) offer no
            // `text/uri-list`, only this text next to `gnome-copied-files`.
            Err(_) if cfg!(all(unix, not(target_os = "macos"))) => {
                files_in_text(&self.0.get_text().ok()?, *written)?
            }
            Err(_) => return None,
        };
        let files: Vec<PathBuf> = files
            .into_iter()
            // arboard splits `text/uri-list` at LF only; its lines end in CRLF.
            .map(|p| match p.to_str() {
                Some(s) if s.ends_with('\r') => PathBuf::from(s.trim_end_matches('\r')),
                _ => p,
            })
            .filter(|p| p.exists())
            .collect();
        (!files.is_empty()).then_some(files)
    }

    fn text(&mut self) -> Option<String> {
        let _one = ONE_AT_A_TIME.lock();
        self.0.get_text().ok().filter(|t| !t.is_empty())
    }

    fn html(&mut self) -> Option<String> {
        let _one = ONE_AT_A_TIME.lock();
        self.0.get().html().ok().filter(|t| !t.is_empty())
    }

    fn image(&mut self) -> Option<Rgba> {
        let _one = ONE_AT_A_TIME.lock();
        let image = self.0.get_image().ok()?;
        Some(Rgba {
            width: image.width,
            height: image.height,
            bytes: image.bytes.into_owned(),
        })
    }

    fn set_text(&mut self, text: &str, html: Option<&str>) -> Result<(), String> {
        let mut written = ONE_AT_A_TIME.lock();
        *written = Some(super::hash_of(&text));
        match html {
            Some(html) => self.0.set_html(html, Some(text)),
            None => self.0.set_text(text),
        }
        .map_err(|e| e.to_string())
    }

    fn set_image(&mut self, image: Rgba) -> Result<(), String> {
        let _one = ONE_AT_A_TIME.lock();
        self.0
            .set_image(arboard::ImageData {
                width: image.width,
                height: image.height,
                bytes: image.bytes.into(),
            })
            .map_err(|e| e.to_string())
    }

    fn set_files(&mut self, files: &[PathBuf]) -> Result<(), String> {
        let _one = ONE_AT_A_TIME.lock();
        // arboard adds CF_HDROP without emptying the clipboard first, so the
        // previous copy's file IDs and text stayed and Explorer pasted those.
        #[cfg(windows)]
        self.0.clear().map_err(|e| e.to_string())?;
        self.0.set().file_list(files).map_err(|e| e.to_string())
    }
}

/// The files in Nautilus' text, unless it is the text we wrote ourselves:
/// a server could otherwise name any local file and get it offered back.
fn files_in_text(text: &str, written: Option<u64>) -> Option<Vec<PathBuf>> {
    if written == Some(super::hash_of(&text)) {
        return None;
    }
    nautilus_files(text)
}

/// The files in `x-special/nautilus-clipboard\ncopy\nfile:///…` text.
fn nautilus_files(text: &str) -> Option<Vec<PathBuf>> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "x-special/nautilus-clipboard" {
        return None;
    }
    let files: Vec<PathBuf> = lines
        .filter_map(|l| l.trim().strip_prefix("file://"))
        .filter_map(percent_decode)
        .map(PathBuf::from)
        .collect();
    (!files.is_empty()).then_some(files)
}

/// shortcut: names that aren't UTF-8 are skipped; decode to OsString if anyone has those.
fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_files_copied_in_a_gtk3_file_manager() {
        let text = "x-special/nautilus-clipboard\ncopy\nfile:///home/a/Gr%C3%BC%C3%9Fe%20x.txt\r\nfile:///home/a/dir\n";
        assert_eq!(
            nautilus_files(text),
            Some(vec![
                PathBuf::from("/home/a/Grüße x.txt"),
                PathBuf::from("/home/a/dir")
            ])
        );
        assert_eq!(nautilus_files("just some text"), None);
        assert_eq!(nautilus_files("x-special/nautilus-clipboard\ncopy\n"), None);
        assert_eq!(percent_decode("bad%2"), None);
    }

    #[test]
    fn text_from_the_server_is_never_read_as_files() {
        let text = "x-special/nautilus-clipboard\ncopy\nfile:///home/a/x.txt\n";
        assert_eq!(
            files_in_text(text, None),
            Some(vec![PathBuf::from("/home/a/x.txt")])
        );
        assert_eq!(
            files_in_text(text, Some(super::super::hash_of(&text))),
            None
        );
    }
}
