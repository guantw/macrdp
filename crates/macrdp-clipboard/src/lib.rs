pub mod pasteboard;
pub mod formats;
pub mod file;
pub mod html;
pub mod transfer;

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
    pending_paste_format: Option<u32>,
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
            pending_paste_format: None,
            superseded_requests: 0,
        }
    }

    /// Build a format list from the current pasteboard contents.
    fn build_format_list(pb: &PasteboardBridge, file_transfer: bool) -> Vec<ClipboardFormat> {
        pb.available_types()
            .iter()
            .filter_map(|uti| {
                let fmt_id = uti_to_rdp_format_id(uti)?;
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
        if self.pending_paste_format == Some(FORMAT_ID_FILE_LIST) || self.transfer_manager.has_pending_requests() {
            self.unlock_client_files();
        }
        // Responses carry no format ID. Discard outstanding replies to earlier copies in order.
        if let Some(previous) = self.pending_paste_format.take() {
            self.superseded_requests += 1;
            if previous == FORMAT_ID_FILE_LIST {
                tracing::warn!("CLIPRDR new copy superseded pending file list");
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
        for id in [FORMAT_ID_FILE_LIST, FORMAT_ID_HTML, 8, 13] {
            if id == FORMAT_ID_FILE_LIST && !self.file_transfer {
                continue;
            }
            let offered = available_formats.iter().find(|format| match (id, format.name()) {
                (FORMAT_ID_FILE_LIST, Some(name)) => name == &ClipboardFormatName::FILE_LIST,
                (FORMAT_ID_HTML, Some(name)) => name == &ClipboardFormatName::HTML,
                _ => format.id().value() == id,
            });
            if let Some(format) = offered {
                self.pending_paste_format = Some(id);
                if id == FORMAT_ID_FILE_LIST {
                    let _ = self.event_sender.send(ServerEvent::ClipboardFileLock);
                    tracing::info!(target: "clipboard_files", format_id = format.id().value(),
                        "CLIPRDR requesting client file list");
                }
                let _ = self.event_sender.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendInitiatePaste(format.id()),
                ));
                break;
            }
        }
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
                match pb.read_image() {
                    Some(png_data) => match png_to_dib(&png_data) {
                        Ok(dib) => FormatDataResponse::new_data(dib),
                        Err(e) => {
                            tracing::warn!("Failed to convert image to DIB: {e}");
                            FormatDataResponse::new_error()
                        }
                    },
                    None => FormatDataResponse::new_error(),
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
            if self.pending_paste_format == Some(FORMAT_ID_FILE_LIST) {
                tracing::warn!(remaining = self.superseded_requests, "CLIPRDR discarded older response while awaiting file list");
            }
            return;
        }
        let format = self.pending_paste_format.take();
        if response.is_error() {
            if format == Some(FORMAT_ID_FILE_LIST) {
                self.unlock_client_files();
                tracing::warn!("CLIPRDR client rejected file list request");
            } else {
                tracing::warn!("Received error format data response from client");
            }
            return;
        }

        match format {
            Some(13) => {
                if let Ok(text) = response.to_unicode_string() {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_string(&text);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                }
            }
            Some(8) => {
                let data = response.data();
                if data.len() >= formats::BITMAPINFOHEADER_SIZE {
                    if let Ok(png_data) = dib_to_png(data) {
                        let pb = PasteboardBridge::new();
                        let new_count = pb.write_image(&png_data);
                        self.last_change_count.store(new_count, Ordering::SeqCst);
                    }
                }
            }
            Some(id) if id == FORMAT_ID_HTML => {
                if let Some(html_content) = crate::html::unwrap_html_format(response.data()) {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_html(&html_content);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                }
            }
            Some(id) if id == FORMAT_ID_FILE_LIST => {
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
            _ => {
                // Fallback: content-based detection for backwards compatibility
                if let Ok(text) = response.to_unicode_string() {
                    let pb = PasteboardBridge::new();
                    let new_count = pb.write_string(&text);
                    self.last_change_count.store(new_count, Ordering::SeqCst);
                    return;
                }
                let data = response.data();
                if data.len() >= formats::BITMAPINFOHEADER_SIZE {
                    let header_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    if header_size == 40 {
                        if let Ok(png_data) = dib_to_png(data) {
                            let pb = PasteboardBridge::new();
                            let new_count = pb.write_image(&png_data);
                            self.last_change_count.store(new_count, Ordering::SeqCst);
                        }
                    }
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
