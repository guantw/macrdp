//! Safe Rust wrapper around macOS NSPasteboard (general pasteboard).
//!
//! objc2 0.6 API notes used here:
//! - `NSPasteboard::generalPasteboard()` returns `Retained<NSPasteboard>` (safe)
//! - `NSPasteboard::types()` returns `Option<Retained<NSArray<NSPasteboardType>>>`
//! - `NSPasteboard::clearContents()` returns `NSInteger` (new change_count)
//! - `NSPasteboard::stringForType()` returns `Option<Retained<NSString>>`
//! - `NSPasteboard::dataForType()` returns `Option<Retained<NSData>>`
//! - `NSPasteboard::setString_forType()` / `setData_forType()` return `bool`
//! - `NSData::with_bytes()` creates NSData from a &[u8]
//! - `NSData::to_vec()` copies bytes into a Vec<u8>

use std::path::PathBuf;

use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF};
use objc2_foundation::{NSData, NSString};
use tracing::{debug, warn};

/// Safe wrapper around `NSPasteboard.generalPasteboard`.
///
/// # Safety
///
/// `NSPasteboard` is not `Send` by default in objc2 because ObjC objects are
/// typically bound to a thread via autorelease pools. However, `PasteboardBridge`
/// is accessed exclusively from a single dedicated polling thread, so it is safe
/// to mark it as `Send`. The caller must ensure no concurrent access from
/// multiple threads.
pub struct PasteboardBridge;

// SAFETY: PasteboardBridge accesses NSPasteboard from a single dedicated
// polling thread only. No concurrent access from multiple threads occurs.
unsafe impl Send for PasteboardBridge {}

impl PasteboardBridge {
    /// Create a new `PasteboardBridge`.
    ///
    /// This does not allocate any ObjC objects; `NSPasteboard::generalPasteboard()`
    /// is called lazily on each method invocation, always returning the same
    /// system-wide singleton.
    pub fn new() -> Self {
        PasteboardBridge
    }

    /// Return the current pasteboard change count.
    ///
    /// Callers can poll this to detect clipboard changes without reading content.
    pub fn change_count(&self) -> i64 {
        let pb = NSPasteboard::generalPasteboard();
        pb.changeCount() as i64
    }

    /// Return all declared type UTI strings on the pasteboard.
    pub fn available_types(&self) -> Vec<String> {
        let pb = NSPasteboard::generalPasteboard();
        match pb.types() {
            None => Vec::new(),
            Some(arr) => {
                let count = arr.count();
                let mut result = Vec::with_capacity(count);
                for i in 0..count {
                    let ns_str = arr.objectAtIndex(i);
                    result.push(ns_str.to_string());
                }
                result
            }
        }
    }

    /// Read plain-text string from the pasteboard, if available.
    pub fn read_string(&self) -> Option<String> {
        let pb = NSPasteboard::generalPasteboard();
        // SAFETY: NSPasteboardTypeString is a valid static reference.
        let type_str: &NSString = unsafe { NSPasteboardTypeString };
        match pb.stringForType(type_str) {
            None => {
                debug!("pasteboard: no string data");
                None
            }
            Some(ns_str) => Some(ns_str.to_string()),
        }
    }

    /// Read image data from the pasteboard as PNG bytes.
    ///
    /// Tries PNG first, then falls back to TIFF (converting to PNG via the
    /// `image` crate).
    pub fn read_image(&self) -> Option<Vec<u8>> {
        let pb = NSPasteboard::generalPasteboard();

        // Try PNG first.
        let png_type: &NSString = unsafe { NSPasteboardTypePNG };
        if let Some(data) = pb.dataForType(png_type) {
            return Some(data.to_vec());
        }

        // Fallback: TIFF -> PNG via image crate.
        let tiff_type: &NSString = unsafe { NSPasteboardTypeTIFF };
        if let Some(data) = pb.dataForType(tiff_type) {
            let bytes = data.to_vec();
            match tiff_to_png(&bytes) {
                Ok(png) => return Some(png),
                Err(e) => warn!("pasteboard: failed to convert TIFF to PNG: {e}"),
            }
        }

        None
    }

    /// Read file URLs from the pasteboard.
    ///
    /// Iterates all pasteboard items to support multi-file copies.
    /// Falls back to a single `stringForType` read if no items are found.
    pub fn read_file_urls(&self) -> Vec<PathBuf> {
        use objc2_app_kit::NSPasteboardTypeFileURL;

        let pb = NSPasteboard::generalPasteboard();
        let file_url_type: &NSString = unsafe { NSPasteboardTypeFileURL };

        let mut result = Vec::new();

        // Iterate pasteboard items for multi-file support.
        if let Some(items) = pb.pasteboardItems() {
            let count = items.count();
            for i in 0..count {
                let item = items.objectAtIndex(i);
                if let Some(url_str) = item.stringForType(file_url_type) {
                    let s = url_str.to_string();
                    if let Some(path) = file_url_str_to_path(&s) {
                        result.push(path);
                    }
                }
            }
        }

        // Fallback: single string read (common case: one file copied).
        if result.is_empty() {
            if let Some(url_str) = pb.stringForType(file_url_type) {
                let s = url_str.to_string();
                if let Some(path) = file_url_str_to_path(&s) {
                    result.push(path);
                }
            }
        }

        result
    }

    /// Read HTML content from the pasteboard (public.html UTI).
    pub fn read_html(&self) -> Option<String> {
        let pb = NSPasteboard::generalPasteboard();
        let html_type = NSString::from_str("public.html");
        match pb.stringForType(&html_type) {
            None => {
                debug!("pasteboard: no HTML data");
                None
            }
            Some(ns_str) => Some(ns_str.to_string()),
        }
    }

    /// Write HTML content to the pasteboard.
    ///
    /// Returns the new change count, or -1 on failure.
    pub fn write_html(&self, html: &str) -> i64 {
        let pb = NSPasteboard::generalPasteboard();
        let change_count = pb.clearContents();

        let ns_str = NSString::from_str(html);
        let html_type = NSString::from_str("public.html");

        if !pb.setString_forType(&ns_str, &html_type) {
            warn!("pasteboard: setString:forType: (HTML) returned false");
            return -1;
        }

        change_count as i64
    }

    /// Write file URLs to the pasteboard.
    ///
    /// Returns the new change count, or -1 on failure.
    pub fn write_file_urls(&self, paths: &[PathBuf]) -> i64 {
        Self::write_urls_to(&NSPasteboard::generalPasteboard(), paths)
    }

    fn write_urls_to(pb: &NSPasteboard, paths: &[PathBuf]) -> i64 {
        use objc2::runtime::ProtocolObject;
        use objc2_foundation::{NSArray, NSURL};

        let urls = paths.iter().map(|path| {
            NSURL::from_file_path(path).map(ProtocolObject::from_retained)
        }).collect::<Option<Vec<_>>>();
        let Some(urls) = urls.filter(|urls| !urls.is_empty()) else { return -1 };
        pb.clearContents();
        if !pb.writeObjects(&NSArray::from_retained_slice(&urls)) {
            warn!("pasteboard: failed to write file URLs");
            return -1;
        }
        pb.changeCount() as i64
    }

    /// Write a plain-text string to the pasteboard.
    ///
    /// Returns the new change count, or -1 on failure.
    pub fn write_string(&self, text: &str) -> i64 {
        let pb = NSPasteboard::generalPasteboard();
        let change_count = pb.clearContents();

        let ns_str = NSString::from_str(text);
        let type_str: &NSString = unsafe { NSPasteboardTypeString };

        if !pb.setString_forType(&ns_str, type_str) {
            warn!("pasteboard: setString:forType: returned false");
            return -1;
        }

        change_count as i64
    }

    /// Write PNG image data to the pasteboard.
    ///
    /// Returns the new change count, or -1 on failure.
    pub fn write_image(&self, png_data: &[u8]) -> i64 {
        let pb = NSPasteboard::generalPasteboard();
        let change_count = pb.clearContents();

        let ns_data = NSData::with_bytes(png_data);
        let png_type: &NSString = unsafe { NSPasteboardTypePNG };

        if !pb.setData_forType(Some(&ns_data), png_type) {
            warn!("pasteboard: setData:forType: returned false");
            return -1;
        }

        change_count as i64
    }

    /// Clear the pasteboard contents.
    ///
    /// Returns the new change count.
    pub fn clear(&self) -> i64 {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents() as i64
    }
}

impl Default for PasteboardBridge {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Convert a `file://` URL string into a `PathBuf`.
fn file_url_str_to_path(url: &str) -> Option<PathBuf> {
    objc2_foundation::NSURL::URLWithString(&NSString::from_str(url))?.to_file_path()
}

/// Convert raw TIFF bytes to PNG bytes using the `image` crate.
fn tiff_to_png(tiff: &[u8]) -> anyhow::Result<Vec<u8>> {
    use image::ImageFormat;
    use std::io::Cursor;

    let img = image::load_from_memory_with_format(tiff, ImageFormat::Tiff)?;
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasteboard_contains_each_file_url_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("一 #1.txt"), dir.path().join("second.txt")];
        for path in &paths { std::fs::write(path, b"").unwrap(); }
        // A private pasteboard exercises AppKit without touching the user's clipboard.
        let pb = NSPasteboard::pasteboardWithUniqueName();
        let count = PasteboardBridge::write_urls_to(&pb, &paths);
        let items = pb.pasteboardItems().unwrap();
        let urls = (0..items.count()).map(|i| {
            let url = items.objectAtIndex(i).stringForType(unsafe { objc2_app_kit::NSPasteboardTypeFileURL })?;
            file_url_str_to_path(&url.to_string())
        }).collect::<Option<Vec<_>>>();
        // SAFETY: releaseGlobally takes no arguments and releases this uniquely named board.
        unsafe { let _: () = objc2::msg_send![&*pb, releaseGlobally]; }
        assert!(count >= 0);
        assert_eq!(urls.unwrap(), paths);
    }
}
