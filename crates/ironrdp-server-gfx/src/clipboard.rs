use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardGeneralCapabilityFlags as Caps, ClipboardPdu, FileContentsRequest, LockDataId,
};
use ironrdp_cliprdr::CliprdrServer;
use ironrdp_core::{decode, impl_as_any};
use ironrdp_pdu::{gcc::ChannelName, PduResult};
use ironrdp_svc::{ChannelFlags, CompressionCondition, SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::ServerEventSender;

pub trait CliprdrServerFactory: CliprdrBackendFactory + ServerEventSender {}

#[derive(Debug)]
pub(crate) struct ClipboardChannel {
    pub inner: CliprdrServer,
    local_caps: Caps,
    can_lock: bool,
    next_id: u32,
    pub active_id: Option<u32>,
}

impl ClipboardChannel {
    pub fn new(backend: Box<dyn CliprdrBackend>) -> Self {
        Self {
            local_caps: backend.client_capabilities(),
            inner: CliprdrServer::new(backend),
            can_lock: false,
            next_id: 1,
            active_id: None,
        }
    }

    pub fn lock_files(&mut self) -> Option<SvcMessage> {
        if !self.can_lock {
            return None;
        }
        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        self.active_id = Some(id);
        tracing::info!(target: "clipboard_files", id, "CLIPRDR locking client files");
        Some(file_message(ClipboardPdu::LockData(LockDataId(id))))
    }

    pub fn request_contents(&self, mut request: FileContentsRequest) -> SvcMessage {
        request.data_id = self.active_id;
        file_message(ClipboardPdu::FileContentsRequest(request))
    }

    pub fn unlock_files(&mut self) -> Option<SvcMessage> {
        let id = self.active_id.take()?;
        tracing::info!(target: "clipboard_files", id, "CLIPRDR unlocking client files");
        Some(file_message(ClipboardPdu::UnlockData(LockDataId(id))))
    }
}

fn file_message(pdu: ClipboardPdu<'static>) -> SvcMessage {
    SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL)
}

impl_as_any!(ClipboardChannel);
impl SvcServerProcessor for ClipboardChannel {}

impl SvcProcessor for ClipboardChannel {
    fn channel_name(&self) -> ChannelName {
        self.inner.channel_name()
    }

    fn compression_condition(&self) -> CompressionCondition {
        self.inner.compression_condition()
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.inner.start()
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        // ironrdp-cliprdr 0.5 reports local flags as negotiated. Read CB_CLIP_CAPS
        // after SVC reassembly so a peer that did not advertise locking never gets it.
        const CB_CLIP_CAPS: u16 = 0x0007;
        if payload.starts_with(&CB_CLIP_CAPS.to_le_bytes()) {
            if let Ok(ClipboardPdu::Capabilities(caps)) = decode(payload) {
                self.can_lock = (self.local_caps & caps.flags())
                    .contains(Caps::STREAM_FILECLIP_ENABLED | Caps::CAN_LOCK_CLIPDATA);
                tracing::info!(target: "clipboard_files", flags = ?caps.flags(), can_lock = self.can_lock,
                    "CLIPRDR client capabilities");
            }
        }
        self.inner.process(payload)
    }
}
