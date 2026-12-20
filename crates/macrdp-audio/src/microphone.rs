use std::io::{self, BufRead, BufReader, IoSlice, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use ironrdp_server::AudioInputSink;
use socket2::SockRef;

extern "C" {
    fn macrdp_microphone_run(rate: u32, channels: u16) -> i32;
}

/// EOF lets the helper restore the default input even if the RDP server crashes.
pub fn run_microphone_helper() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--rdp-microphone")) {
        return;
    }
    let rate = args.next().and_then(|s| s.to_str()?.parse().ok());
    let channels = args.next().and_then(|s| s.to_str()?.parse().ok());
    let status = match (rate, channels) {
        (Some(rate @ (16_000 | 44_100 | 48_000)), Some(channels @ (1 | 2))) => unsafe {
            macrdp_microphone_run(rate, channels)
        },
        _ => 2,
    };
    std::process::exit(status);
}

pub(crate) fn input() -> Box<dyn AudioInputSink> {
    Box::new(Microphone::Waiting)
}

enum Microphone {
    Waiting,
    Streaming {
        socket: UnixStream,
        partial_frame: Vec<u8>,
    },
    Unavailable,
}

impl Microphone {
    fn start(rate: u32, channels: u16) -> io::Result<Self> {
        let started = std::time::Instant::now();
        let (socket, reader) = UnixStream::pair()?;
        // Buffer up to two seconds of PCM while Core Audio publishes the device.
        // A slow helper must never block the RDP graphics and input loop.
        let capacity = 2 * rate as usize * usize::from(channels) * size_of::<i16>();
        if let Err(error) = SockRef::from(&socket)
            .set_send_buffer_size(capacity)
            .and_then(|_| SockRef::from(&reader).set_recv_buffer_size(capacity))
        {
            tracing::warn!(%error, "Could not enlarge the remote microphone buffer");
        }
        socket.set_nonblocking(true)?;
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--rdp-microphone")
            .arg(rate.to_string())
            .arg(channels.to_string())
            .stdin(Stdio::from(OwnedFd::from(reader)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let log = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(log).lines().map_while(Result::ok) {
                if line.starts_with("Remote input ready") {
                    tracing::debug!(target: "macrdp_perf", "Remote microphone first PCM to ready signal {} ms, {line}", started.elapsed().as_millis());
                } else if line.starts_with("Peak PCM before HAL") {
                    tracing::debug!(target: "macrdp_perf", "Remote microphone: {line}");
                } else {
                    tracing::info!("Remote microphone: {line}");
                }
            }
            if let Ok(status) = child.wait() {
                if !status.success() {
                    tracing::warn!(%status, "Remote microphone stopped");
                }
            }
        });
        Ok(Self::Streaming {
            socket,
            partial_frame: Vec::new(),
        })
    }
}

impl AudioInputSink for Microphone {
    fn write(&mut self, rate: u32, channels: u16, samples: &[u8]) {
        if matches!(self, Self::Waiting) {
            *self = match Self::start(rate, channels) {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(%error, "Could not start remote microphone");
                    Self::Unavailable
                }
            };
        }
        if let Self::Streaming {
            socket,
            partial_frame,
        } = self
        {
            match socket.write_vectored(&[IoSlice::new(partial_frame), IoSlice::new(samples)]) {
                Ok(0) => *self = Self::Unavailable,
                Ok(n) if n < partial_frame.len() => {
                    partial_frame.drain(..n);
                }
                Ok(n) => {
                    let written = n - partial_frame.len();
                    partial_frame.clear();
                    // A short write can split a stereo frame. Finish it before the
                    // next packet; only whole frames may be dropped on overload.
                    let frame_bytes = usize::from(channels) * size_of::<i16>();
                    let end = written.next_multiple_of(frame_bytes);
                    partial_frame.extend_from_slice(&samples[written..end]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => {
                    tracing::warn!(%error, "Remote microphone input closed");
                    *self = Self::Unavailable;
                }
            }
        }
    }

    fn close(&mut self) {
        *self = Self::Waiting;
    }
}
