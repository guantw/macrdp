use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    Capabilities, ClipboardGeneralCapabilityFlags as Caps, ClipboardPdu, ClipboardProtocolVersion, FileContentsRequest,
    FormatListResponse, LockDataId,
};
use ironrdp_core::{decode, impl_as_any};
use ironrdp_pdu::{decode_err, gcc::ChannelName, PduResult};
use ironrdp_svc::{ChannelFlags, CompressionCondition, SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::ServerEventSender;

pub trait CliprdrServerFactory: CliprdrBackendFactory + ServerEventSender {}

#[derive(Debug, PartialEq)]
enum State {
    Starting,
    Ready,
    Failed,
}

// The Mac backend owns file lists, locks, outstanding formats and stream IDs.
// Use the wire PDUs directly so that a second file-transfer state machine cannot
// acquire another lock or consume responses to our own queued requests.
#[derive(Debug)]
pub(crate) struct ClipboardChannel {
    backend: Box<dyn CliprdrBackend>,
    caps: Capabilities,
    state: State,
    can_lock: bool,
    next_id: u32,
    pub active_id: Option<u32>,
}

impl ClipboardChannel {
    pub fn new(backend: Box<dyn CliprdrBackend>) -> Self {
        Self {
            caps: Capabilities::new(
                ClipboardProtocolVersion::V2,
                Caps::USE_LONG_FORMAT_NAMES | backend.client_capabilities(),
            ),
            backend,
            state: State::Starting,
            can_lock: false,
            next_id: 1,
            active_id: None,
        }
    }

    pub fn ready(&self) -> bool {
        self.state == State::Ready
    }

    pub fn uses_long_names(&self) -> bool {
        self.caps.flags().contains(Caps::USE_LONG_FORMAT_NAMES)
    }

    pub fn lock_files(&mut self) -> Option<SvcMessage> {
        if !self.can_lock {
            return None;
        }
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        self.active_id = Some(id);
        tracing::info!(target: "clipboard_files", id, "CLIPRDR locking client files");
        Some(clipboard_message(ClipboardPdu::LockData(LockDataId(id))))
    }

    pub fn request_contents(&self, mut request: FileContentsRequest) -> SvcMessage {
        request.data_id = self.active_id;
        clipboard_message(ClipboardPdu::FileContentsRequest(request))
    }

    pub fn unlock_files(&mut self) -> Option<SvcMessage> {
        let id = self.active_id.take()?;
        tracing::info!(target: "clipboard_files", id, "CLIPRDR unlocking client files");
        Some(clipboard_message(ClipboardPdu::UnlockData(LockDataId(id))))
    }
}

pub(crate) fn clipboard_message(pdu: ClipboardPdu<'static>) -> SvcMessage {
    SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL)
}

impl_as_any!(ClipboardChannel);
impl SvcServerProcessor for ClipboardChannel {}

impl SvcProcessor for ClipboardChannel {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"cliprdr\0")
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::WhenRdpDataIsCompressed
    }

    fn max_message_size(&self) -> Option<usize> {
        self.backend.max_message_size()
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        Ok(vec![
            clipboard_message(ClipboardPdu::Capabilities(self.caps.clone())),
            clipboard_message(ClipboardPdu::MonitorReady),
        ])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        if self.state == State::Failed {
            return Ok(Vec::new());
        }
        match decode::<ClipboardPdu<'_>>(payload).map_err(|e| decode_err!(e))? {
            ClipboardPdu::Capabilities(caps) => {
                self.caps.downgrade(&caps);
                let flags = self.caps.flags();
                self.can_lock = flags.contains(Caps::STREAM_FILECLIP_ENABLED | Caps::CAN_LOCK_CLIPDATA);
                self.backend.on_process_negotiated_capabilities(flags);
            }
            ClipboardPdu::FormatList(list) => {
                let formats = list.get_formats(self.uses_long_names())?;
                if !self.ready() {
                    self.state = State::Ready;
                    self.backend.on_ready();
                }
                self.backend.on_remote_copy(&formats);
                return Ok(vec![clipboard_message(ClipboardPdu::FormatListResponse(
                    FormatListResponse::Ok,
                ))]);
            }
            ClipboardPdu::FormatListResponse(FormatListResponse::Fail) => {
                tracing::warn!("Client rejected clipboard formats");
                self.state = State::Failed;
            }
            ClipboardPdu::MonitorReady => self.backend.on_request_format_list(),
            ClipboardPdu::LockData(id) => self.backend.on_lock(id),
            ClipboardPdu::UnlockData(id) => self.backend.on_unlock(id),
            ClipboardPdu::FormatDataRequest(request) => self.backend.on_format_data_request(request),
            ClipboardPdu::FormatDataResponse(response) => self.backend.on_format_data_response(response),
            ClipboardPdu::FileContentsRequest(request) => self.backend.on_file_contents_request(request),
            ClipboardPdu::FileContentsResponse(response) => self.backend.on_file_contents_response(response),
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok) | ClipboardPdu::TemporaryDirectory(_) => {}
        }
        Ok(Vec::new())
    }
}
