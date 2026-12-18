pub mod pasteboard;
pub mod formats;
pub mod file;
pub mod html;
pub mod transfer;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory, ClipboardMessage};
use ironrdp_cliprdr::pdu::*;
use ironrdp_core::{impl_as_any, IntoOwned};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;

use crate::formats::{uti_to_rdp_format_id, png_to_dib, dib_to_png, FORMAT_ID_HTML, FORMAT_ID_FILE_LIST};
use crate::pasteboard::PasteboardBridge;
use crate::transfer::FileTransferManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteFormat {
    FileList,
    Html,
    Png,
    DibV5,
    Dib,
    Text,
}

/// macOS clipboard backend implementing the CLIPRDR protocol.
///
/// Bridges between NSPasteboard and RDP CLIPRDR channel with:
/// - A polling thread that checks `NSPasteboard.changeCount` every 500ms
/// - Anti-echo mechanism to prevent clipboard feedback loops
/// - Text clipboard support (CF_UNICODETEXT <-> NSPasteboard text)
pub struct MacClipboardBackend {
    event_sender: mpsc::UnboundedSender<ServerEvent>,
    last_change_count: Arc<AtomicI64>,
    file_transfer: bool,
    transfer_manager: FileTransferManager,
    temp_dir: PathBuf,
    poll_handle: Option<JoinHandle<()>>,
    stop_signal: Arc<AtomicBool>,
    locked: bool,
    // Only the front has been requested. Other entries are alternate encodings
    // of that same image. Registered IDs are assigned by the remote client.
    paste_formats: VecDeque<(PasteFormat, ClipboardFormatId)>,
    superseded_requests: usize,
}

impl fmt::Debug for MacClipboardBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacClipboardBackend")
            .field("temp_dir", &self.temp_dir)
            .finish_non_exhaustive()
    }
}

impl_as_any!(MacClipboardBackend);

impl MacClipboardBackend {
    pub fn new(event_sender: mpsc::UnboundedSender<ServerEvent>, temp_dir: PathBuf, max_file_size: u64) -> Self {
        std::fs::create_dir_all(&temp_dir).ok();
        Self {
            event_sender,
            last_change_count: Arc::new(AtomicI64::new(0)),
            file_transfer: true,
            transfer_manager: FileTransferManager::new(temp_dir.clone(), max_file_size),
            temp_dir,
            poll_handle: None,
            stop_signal: Arc::new(AtomicBool::new(false)),
            locked: false,
            paste_formats: VecDeque::new(),
            superseded_requests: 0,
        }
    }

    /// Build a format list from the current pasteboard contents.
    fn build_format_list(pb: &PasteboardBridge, file_transfer: bool) -> Vec<ClipboardFormat> {
        pb.available_types()
            .iter()
            .filter_map(|uti| {
                let fmt_id = uti_to_rdp_format_id(uti)?;
                if fmt_id == ClipboardFormatId::CF_DIB.value() {
                    tracing::info!(target: "clipboard_images", "CLIPRDR Mac image available as DIB");
                }
                if fmt_id == FORMAT_ID_FILE_LIST {
                    tracing::info!(target: "clipboard_files", file_transfer, "CLIPRDR Mac file URLs available");
                    if !file_transfer { return None; }
                }
                let mut fmt = ClipboardFormat::new(ClipboardFormatId::new(fmt_id));
                match fmt_id {
                    FORMAT_ID_HTML => { fmt = fmt.with_name(ClipboardFormatName::HTML); }
                    FORMAT_ID_FILE_LIST => { fmt = fmt.with_name(ClipboardFormatName::FILE_LIST); }
                    _ => {}
                }
                Some(fmt)
            })
            .collect()
    }

    fn request_next_format(&self) {
        let Some(&(format, id)) = self.paste_formats.front() else { return };
        let format_id = id.value();
        match format {
            PasteFormat::FileList => {
                let _ = self.event_sender.send(ServerEvent::ClipboardFileLock);
                tracing::info!(target: "clipboard_files", format_id, "CLIPRDR requesting client file list");
            }
            PasteFormat::Png | PasteFormat::DibV5 | PasteFormat::Dib => {
                tracing::info!(target: "clipboard_images", ?format, format_id, "CLIPRDR requesting client image");
            }
            _ => {}
        }
        if self.event_sender.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiatePaste(id))).is_err() {
            tracing::warn!(?format, format_id, "CLIPRDR could not queue format request");
        }
    }

    fn receive_image(&mut self, format: PasteFormat, data: &[u8]) {
        let bytes = data.len();
        let png = if format == PasteFormat::Png {
            // Validate before clearing the pasteboard, then keep the original PNG.
            image::load_from_memory_with_format(data, image::ImageFormat::Png)
                .map(|image| {
                    tracing::info!(target: "clipboard_images", width = image.width(), height = image.height(),
                        bytes, "CLIPRDR received PNG");
                    Cow::Borrowed(data)
                })
                .map_err(|_| anyhow::anyhow!("Invalid or truncated PNG"))
        } else {
            dib_to_png(data).map(Cow::Owned)
        };
        match png {
            Ok(png) => {
                self.paste_formats.clear();
                let count = PasteboardBridge::new().write_image(&png);
                if count >= 0 {
                    self.last_change_count.store(count, Ordering::SeqCst);
                    tracing::info!(target: "clipboard_images", ?format, bytes, png_bytes = png.len(),
                        change_count = count, "CLIPRDR published image to Mac pasteboard");
                } else {
                    tracing::warn!(?format, bytes, "CLIPRDR failed to publish image to Mac pasteboard");
                }
            }
            Err(error) => {
                tracing::warn!(?format, bytes, %error, alternatives = self.paste_formats.len(),
                    "CLIPRDR failed to decode client image");
                self.request_next_format();
            }
        }
    }

    fn unlock_client_files(&self) {
        let _ = self.event_sender.send(ServerEvent::ClipboardFileUnlock);
    }

    fn publish_received_files(&mut self) {
        if self.transfer_manager.all_incoming_complete() {
            self.unlock_client_files();
            let paths = self.transfer_manager.flush_incoming_files();
            if !paths.is_empty() {
                let pb = PasteboardBridge::new();
                let new_count = pb.write_file_urls(&paths);
                if new_count >= 0 {
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                    tracing::info!(target: "clipboard_files", count = paths.len(), "CLIPRDR published files to Mac pasteboard");
                } else {
                    tracing::warn!(count = paths.len(), "CLIPRDR failed to publish files to Mac pasteboard");
                }
            } else {
                tracing::warn!("CLIPRDR no complete files to publish");
            }
        }
    }
}

impl CliprdrBackend for MacClipboardBackend {
    fn temporary_directory(&self) -> &str {
        self.temp_dir.to_str().unwrap_or("/tmp/macrdp-clipboard")
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        if !self.file_transfer {
            return ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES;
        }
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
    }

    fn on_ready(&mut self) {
        // Initialize change count and start polling thread
        let pb = PasteboardBridge::new();
        let initial = pb.change_count();
        self.last_change_count.store(initial, Ordering::SeqCst);

        let last = self.last_change_count.clone();
        let sender = self.event_sender.clone();
        let stop = self.stop_signal.clone();
        let file_transfer = self.file_transfer;

        self.poll_handle = Some(std::thread::spawn(move || {
            let bridge = PasteboardBridge::new();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                let current = bridge.change_count();
                let prev = last.swap(current, Ordering::SeqCst);
                if current != prev {
                    // Clipboard changed -- build format list and notify server
                    let formats = Self::build_format_list(&bridge, file_transfer);
                    if !formats.is_empty() {
                        let _ = sender.send(ServerEvent::Clipboard(
                            ClipboardMessage::SendInitiateCopy(formats),
                        ));
                    }
                }
            }
        }));
        tracing::info!("Clipboard polling started");
    }

    fn on_process_negotiated_capabilities(&mut self, caps: ClipboardGeneralCapabilityFlags) {
        self.file_transfer &= caps.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
        tracing::info!(target: "clipboard_files", flags = ?caps, file_transfer = self.file_transfer,
            "CLIPRDR backend capabilities");
    }

    fn on_request_format_list(&mut self) {
        let formats = Self::build_format_list(&PasteboardBridge::new(), self.file_transfer);
        let _ = self.event_sender.send(ServerEvent::Clipboard(
            ClipboardMessage::SendInitiateCopy(formats),
        ));
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let previous = self.paste_formats.pop_front();
        self.paste_formats.clear();
        if matches!(previous, Some((PasteFormat::FileList, _))) || self.transfer_manager.has_pending_requests() {
            self.unlock_client_files();
        }
        // Responses carry no format ID. Discard outstanding replies to earlier copies in order.
        if let Some((format, _)) = previous {
            self.superseded_requests += 1;
            if format == PasteFormat::FileList {
                tracing::warn!("CLIPRDR new copy superseded pending file list");
            } else if matches!(format, PasteFormat::Png | PasteFormat::DibV5 | PasteFormat::Dib) {
                tracing::info!(target: "clipboard_images", ?format, "CLIPRDR new copy superseded pending image");
            }
        }
        self.transfer_manager.set_incoming_descriptors(Vec::new());
        let has_list = available_formats.iter().any(|f| f.name() == Some(&ClipboardFormatName::FILE_LIST));
        let has_contents = available_formats.iter().any(|f| f.name().map(ClipboardFormatName::value) == Some("FileContents"));
        let has_drop = available_formats.iter().any(|f| f.id() == ClipboardFormatId::CF_HDROP);
        if has_list || has_contents || has_drop {
            tracing::info!(target: "clipboard_files", has_list, has_contents, has_drop,
                file_transfer = self.file_transfer, "CLIPRDR client offered file formats");
        }
        let named = |name: ClipboardFormatName, fallback| {
            available_formats.iter().find(|f| match f.name() {
                Some(n) => n == &name,
                None => f.id().value() == fallback,
            }).map(ClipboardFormat::id)
        };
        let has = |id| available_formats.iter().any(|f| f.id() == id);
        let png = available_formats.iter().find(|f| f.name().is_some_and(|name| {
            name.value().eq_ignore_ascii_case("PNG") || name.value().eq_ignore_ascii_case("image/png")
        })).map(ClipboardFormat::id);
        let dib_v5 = has(ClipboardFormatId::CF_DIBV5);
        let dib = has(ClipboardFormatId::CF_DIB);
        if let Some(id) = named(ClipboardFormatName::FILE_LIST, FORMAT_ID_FILE_LIST).filter(|_| self.file_transfer) {
            self.paste_formats.push_back((PasteFormat::FileList, id));
        } else if let Some(id) = named(ClipboardFormatName::HTML, FORMAT_ID_HTML) {
            self.paste_formats.push_back((PasteFormat::Html, id));
        } else if png.is_some() || dib_v5 || dib {
            if let Some(id) = png {
                self.paste_formats.push_back((PasteFormat::Png, id));
            }
            if dib_v5 {
                self.paste_formats.push_back((PasteFormat::DibV5, ClipboardFormatId::CF_DIBV5));
            }
            if dib {
                self.paste_formats.push_back((PasteFormat::Dib, ClipboardFormatId::CF_DIB));
            }
        } else if has(ClipboardFormatId::CF_UNICODETEXT) {
            self.paste_formats.push_back((PasteFormat::Text, ClipboardFormatId::CF_UNICODETEXT));
        }
        tracing::info!(target: "clipboard_images", png_id = ?png.map(|id| id.value()), dib_v5, dib,
            bitmap = has(ClipboardFormatId::CF_BITMAP), selected = ?self.paste_formats.front().map(|p| p.0),
            "CLIPRDR client image formats");
        self.request_next_format();
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let pb = PasteboardBridge::new();
        let format_id = request.format.value();

        let response = match format_id {
            13 => {
                // CF_UNICODETEXT -- use ironrdp's built-in unicode string helper
                match pb.read_string() {
                    Some(text) => FormatDataResponse::new_unicode_string(&text),
                    None => FormatDataResponse::new_error(),
                }
            }
            8 => {
                // CF_DIB — convert macOS image to Windows DIB
                tracing::info!(target: "clipboard_images", "CLIPRDR client requested Mac image");
                match pb.read_image() {
                    Some(png_data) => match png_to_dib(&png_data) {
                        Ok(dib) => {
                            tracing::info!(target: "clipboard_images", png_bytes = png_data.len(), bytes = dib.len(),
                                "CLIPRDR prepared Mac image as DIB");
                            FormatDataResponse::new_data(dib)
                        }
                        Err(e) => {
                            tracing::warn!("CLIPRDR failed to convert Mac image to DIB: {e}");
                            FormatDataResponse::new_error()
                        }
                    },
                    None => {
                        tracing::warn!("CLIPRDR Mac pasteboard image unavailable");
                        FormatDataResponse::new_error()
                    }
                }
            }
            id if id == FORMAT_ID_HTML => {
                match pb.read_html() {
                    Some(html_content) => {
                        let data = crate::html::wrap_html_format(&html_content);
                        FormatDataResponse::new_data(data)
                    }
                    None => FormatDataResponse::new_error(),
                }
            }
            id if id == FORMAT_ID_FILE_LIST && self.file_transfer => {
                let paths = pb.read_file_urls();
                let selected = paths.len();
                self.transfer_manager.set_local_files(paths);
                let file_list = self.transfer_manager.build_file_list();
                tracing::info!(target: "clipboard_files", selected, eligible = file_list.files.len(),
                    "CLIPRDR client requested Mac file list");
                match FormatDataResponse::new_file_list(&file_list) {
                    Ok(resp) => resp,
                    Err(e) => {
                        tracing::warn!("CLIPRDR failed to encode file list: {e}");
                        FormatDataResponse::new_error()
                    }
                }
            }
            _ => {
                tracing::warn!(format_id, "Unsupported clipboard format requested");
                FormatDataResponse::new_error()
            }
        };

        // Convert to owned and send
        let owned: OwnedFormatDataResponse = response.into_owned();
        let _ = self.event_sender.send(ServerEvent::Clipboard(
            ClipboardMessage::SendFormatData(owned),
        ));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if self.superseded_requests > 0 {
            self.superseded_requests -= 1;
            if matches!(self.paste_formats.front(), Some((PasteFormat::FileList, _))) {
                tracing::warn!(remaining = self.superseded_requests, "CLIPRDR discarded older response while awaiting file list");
            } else {
                tracing::info!(target: "clipboard_images", remaining = self.superseded_requests,
                    "CLIPRDR discarded superseded format response");
            }
            return;
        }
        let format = self.paste_formats.pop_front().map(|p| p.0);
        if response.is_error() {
            if format == Some(PasteFormat::FileList) {
                self.unlock_client_files();
                tracing::warn!("CLIPRDR client rejected file list request");
            } else if matches!(format, Some(PasteFormat::Png | PasteFormat::DibV5 | PasteFormat::Dib)) {
                tracing::warn!(?format, alternatives = self.paste_formats.len(), "CLIPRDR client rejected image request");
                self.request_next_format();
            } else {
                tracing::warn!("Received error format data response from client");
            }
            return;
        }

        match format {
            Some(PasteFormat::Text) => {
                if let Ok(text) = response.to_unicode_string() {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_string(&text);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                }
            }
            Some(image @ (PasteFormat::Png | PasteFormat::DibV5 | PasteFormat::Dib)) => {
                self.receive_image(image, response.data());
            }
            Some(PasteFormat::Html) => {
                if let Some(html_content) = crate::html::unwrap_html_format(response.data()) {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_html(&html_content);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                }
            }
            Some(PasteFormat::FileList) => {
                let Ok(file_list) = response.to_file_list() else {
                    self.unlock_client_files();
                    tracing::warn!(bytes = response.data().len(), "CLIPRDR invalid client file list");
                    return;
                };
                tracing::info!(target: "clipboard_files", count = file_list.files.len(),
                    bytes = response.data().len(), "CLIPRDR received client file list");
                if file_list.files.is_empty() {
                    self.unlock_client_files();
                    return;
                }
                self.transfer_manager.set_incoming_descriptors(file_list.files);
                for req in self.transfer_manager.generate_contents_requests() {
                    let _ = self.event_sender.send(ServerEvent::ClipboardFileContentsRequest(req));
                }
                self.publish_received_files();
            }
            None => {
                // Fallback: content-based detection for backwards compatibility
                if let Ok(text) = response.to_unicode_string() {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_string(&text);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                    return;
                }
                let data = response.data();
                if data.starts_with(&40u32.to_le_bytes()) {
                    self.receive_image(PasteFormat::Dib, data);
                }
            }
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        tracing::info!(target: "clipboard_files", stream = request.stream_id, index = request.index,
            flags = ?request.flags, offset = request.position, bytes = request.requested_size,
            data_id = ?request.data_id, "CLIPRDR client requested Mac file contents");
        let response = self.transfer_manager.handle_contents_request(&request);
        let owned: OwnedFileContentsResponse = response.into_owned();
        let _ = self.event_sender.send(ServerEvent::ClipboardFileContents(owned));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(request) = self.transfer_manager.handle_contents_response(&response) {
            let _ = self.event_sender.send(ServerEvent::ClipboardFileContentsRequest(request));
        }

        self.publish_received_files();
    }

    fn on_lock(&mut self, _data_id: LockDataId) {
        self.locked = true;
        self.transfer_manager.lock();
    }

    fn on_unlock(&mut self, _data_id: LockDataId) {
        self.locked = false;
        self.transfer_manager.unlock();
    }
}

impl Drop for MacClipboardBackend {
    fn drop(&mut self) {
        self.stop_signal.store(true, Ordering::SeqCst);
        if let Some(handle) = self.poll_handle.take() {
            let _ = handle.join();
        }
    }
}

// --- Factory ---

/// Factory for creating `MacClipboardBackend` instances.
///
/// Implements `CliprdrServerFactory` which combines `CliprdrBackendFactory`
/// and `ServerEventSender`. The event sender is injected by the server
/// before `build_cliprdr_backend` is called.
pub struct MacClipboardFactory {
    event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    temp_dir: PathBuf,
    max_file_size: u64,
    file_transfer: bool,
}

impl MacClipboardFactory {
    pub fn new(temp_dir: PathBuf, max_file_size_mb: u32, file_transfer: bool) -> Self {
        tracing::info!(target: "clipboard_files", file_transfer, max_file_size_mb, "CLIPRDR file transfer configured");
        Self {
            event_sender: None,
            file_transfer,
            temp_dir,
            max_file_size: max_file_size_mb as u64 * 1024 * 1024,
        }
    }
}

impl CliprdrBackendFactory for MacClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let mut backend = MacClipboardBackend::new(
            self.event_sender
                .clone()
                .expect("event sender not set before building clipboard backend"),
            self.temp_dir.clone(),
            self.max_file_size,
        );
        backend.file_transfer = self.file_transfer;
        Box::new(backend)
    }
}

impl ServerEventSender for MacClipboardFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.event_sender = Some(sender);
    }
}

impl CliprdrServerFactory for MacClipboardFactory {}
