//! High-quality DJI Mic Bluetooth audio bridge.
//!
//! The transmitter's Classic Bluetooth HFP link is limited to 16 kHz mSBC and
//! opening HFP SCO from an application can also interrupt the companion data
//! stream. However the same RFCOMM channel 12 carries the raw 48 kHz / 5 ms
//! LC3plus audio frames (111 bytes/frame) together with button/status frames.
//! This module opens RFCOMM channel 12 directly (as a normal user), decodes
//! those frames with the vendored Google liblc3 library, and feeds 48 kHz
//! stereo S16LE PCM into a PipeWire `module-pipe-tunnel` virtual source.

use crate::ble;
use std::collections::VecDeque;
use std::ffi::{c_int, c_uint, c_void, CString};
use std::path::Path;
use std::time::{Duration, Instant};

const AF_BLUETOOTH: c_int = 31;
const BTPROTO_RFCOMM: c_int = 3;
const RFCOMM_CHANNEL: u8 = 12;
const LC3_FRAME_SAMPLES: usize = 240;
const LC3_FRAME_BYTES: usize = 111;
const LC3_PCM_FORMAT_FLOAT: c_int = 3;
const AUDIO_GAIN: f32 = 3.5;
const PCM_BYTES_PER_SEC: f64 = 192_000.0; // 48 kHz * 2 channels * 2 bytes
const PCM_PRIME_BYTES: usize = 5_760; // 30 ms jitter cushion
const PCM_TARGET_TRIM_BYTES: usize = 9_600; // 50 ms target after a drift trim
const PCM_MAX_FILL_BYTES: usize = 23_040; // 120 ms drift cap

extern "C" {
    fn lc3_decoder_size(dt_us: c_int, sr_hz: c_int) -> c_uint;
    fn lc3_setup_decoder(
        dt_us: c_int,
        sr_hz: c_int,
        sr_pcm_hz: c_int,
        mem: *mut c_void,
    ) -> *mut c_void;
    fn lc3_decode(
        decoder: *mut c_void,
        input: *const c_void,
        nbytes: c_int,
        fmt: c_int,
        pcm: *mut c_void,
        stride: c_int,
    ) -> c_int;
}

#[repr(C)]
struct SockaddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

struct Lc3Decoder {
    _mem: Vec<usize>,
    handle: *mut c_void,
}

impl Lc3Decoder {
    fn new() -> Option<Self> {
        let size = unsafe { lc3_decoder_size(5000, 48000) } as usize;
        if size == 0 {
            return None;
        }
        let words = size.div_ceil(std::mem::size_of::<usize>());
        let mut mem = vec![0usize; words];
        let handle = unsafe {
            lc3_setup_decoder(5000, 48000, 0, mem.as_mut_ptr() as *mut c_void)
        };
        if handle.is_null() {
            None
        } else {
            Some(Self { _mem: mem, handle })
        }
    }

    fn decode(&mut self, frame: Option<&[u8]>, out: &mut [f32; LC3_FRAME_SAMPLES]) -> bool {
        let (ptr, len) = match frame {
            Some(f) => (f.as_ptr() as *const c_void, f.len() as c_int),
            None => (std::ptr::null(), 0),
        };
        let rc = unsafe {
            lc3_decode(
                self.handle,
                ptr,
                len,
                LC3_PCM_FORMAT_FLOAT,
                out.as_mut_ptr() as *mut c_void,
                1,
            )
        };
        rc >= 0
    }
}

pub fn default_bt_audio_pipe() -> String {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return format!("{xdg}/dji-mic-mini-kde/dji-mic-48k.pipe");
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/.local/share/dji-mic-mini-kde/dji-mic-48k.pipe")
}

fn parse_mac_bytes(mac: &str) -> Option<[u8; 6]> {
    let parts: Vec<u8> = mac
        .split(':')
        .map(|p| u8::from_str_radix(p, 16))
        .collect::<Result<_, _>>()
        .ok()?;
    if parts.len() != 6 {
        return None;
    }
    // BlueZ / libbluetooth `bdaddr_t` stores the MAC in reverse byte order.
    let mut out = [0u8; 6];
    for i in 0..6 {
        out[i] = parts[5 - i];
    }
    Some(out)
}

fn open_rfcomm(address: &str, channel: u8) -> Result<c_int, String> {
    let bdaddr = parse_mac_bytes(address).ok_or_else(|| format!("Invalid Bluetooth MAC '{address}'"))?;
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_STREAM, BTPROTO_RFCOMM) };
    if fd < 0 {
        return Err(format!(
            "socket(AF_BLUETOOTH) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let sa = SockaddrRc {
        rc_family: AF_BLUETOOTH as libc::sa_family_t,
        rc_bdaddr: bdaddr,
        rc_channel: channel,
    };
    let rc = unsafe {
        libc::connect(
            fd,
            &sa as *const SockaddrRc as *const libc::sockaddr,
            std::mem::size_of::<SockaddrRc>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("RFCOMM connect {address} channel {channel} failed: {err}"));
    }
    Ok(fd)
}

fn ensure_fifo(path: &str) -> Result<(), String> {
    if Path::new(path).exists() {
        return Ok(());
    }
    if let Some(parent) = Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let cpath = CString::new(path).map_err(|_| "Invalid FIFO path".to_string())?;
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("mkfifo {path} failed: {err}"));
        }
    }
    Ok(())
}

fn open_fifo(path: &str) -> Option<c_int> {
    let cpath = CString::new(path).ok()?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
    if fd < 0 {
        None
    } else {
        Some(fd)
    }
}

struct PcmPacer {
    buf: VecDeque<u8>,
    primed: bool,
    last_emit: Instant,
    owed_bytes: f64,
}

impl PcmPacer {
    fn new() -> Self {
        Self {
            buf: VecDeque::new(),
            primed: false,
            last_emit: Instant::now(),
            owed_bytes: 0.0,
        }
    }

    fn push(&mut self, samples: &[f32; LC3_FRAME_SAMPLES]) {
        for &raw in samples {
            let y = (raw * AUDIO_GAIN).tanh().clamp(-1.0, 1.0);
            let v = (y * 32767.0) as i16;
            let b = v.to_le_bytes();
            // Duplicate mono transmitter audio to stereo FL/FR for PipeWire.
            self.buf.push_back(b[0]);
            self.buf.push_back(b[1]);
            self.buf.push_back(b[0]);
            self.buf.push_back(b[1]);
        }
        if !self.primed && self.buf.len() >= PCM_PRIME_BYTES {
            self.primed = true;
            self.last_emit = Instant::now();
            self.owed_bytes = 0.0;
        }
        self.trim_drift();
    }

    fn trim_drift(&mut self) {
        if self.buf.len() > PCM_MAX_FILL_BYTES {
            let drop_n = self.buf.len() - PCM_TARGET_TRIM_BYTES;
            self.buf.drain(..drop_n);
        }
    }

    fn emit(&mut self, fifo_fd: &mut c_int) {
        if !self.primed || *fifo_fd < 0 {
            self.last_emit = Instant::now();
            self.owed_bytes = 0.0;
            return;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_emit).as_secs_f64();
        self.last_emit = now;
        self.owed_bytes = (self.owed_bytes + elapsed * PCM_BYTES_PER_SEC).min(0.1 * PCM_BYTES_PER_SEC);
        let budget = (self.owed_bytes as usize).min(self.buf.len());
        if budget == 0 {
            return;
        }
        let mut written = 0usize;
        while written < budget && *fifo_fd >= 0 && !self.buf.is_empty() {
            let (head, tail) = self.buf.as_slices();
            let slice = if !head.is_empty() { head } else { tail };
            let take = slice.len().min(budget - written);
            let n = unsafe {
                libc::write(
                    *fifo_fd,
                    slice.as_ptr() as *const c_void,
                    take,
                )
            };
            if n > 0 {
                self.buf.drain(..n as usize);
                written += n as usize;
                continue;
            }
            if n == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                break;
            }
            unsafe { libc::close(*fifo_fd) };
            *fifo_fd = -1;
            break;
        }
        if written > 0 {
            self.owed_bytes = (self.owed_bytes - written as f64).max(0.0);
        }
        if *fifo_fd < 0 {
            self.owed_bytes = 0.0;
        }
    }
}

struct StreamStats {
    audio_frames: usize,
    status_frames: usize,
}

fn pump_rfcomm_stream(
    stream: &mut Vec<u8>,
    decoder: &mut Lc3Decoder,
    last_seq: &mut Option<u8>,
    pacer: &mut PcmPacer,
) -> StreamStats {
    let mut stats = StreamStats {
        audio_frames: 0,
        status_frames: 0,
    };
    while let Some(start) = stream.iter().position(|&b| b == 0xaa) {
        if start > 0 {
            stream.drain(..start);
        }
        if stream.len() < 4 {
            break;
        }
        let header = ((stream[1] as usize) << 8) | stream[2] as usize;
        let audio_count = (header >> 10) & 0x0f;
        if (header >> 14) != 0 || audio_count > 8 {
            stream.remove(0);
            continue;
        }
        let end = 3 + audio_count * 125 + (header & 1023);
        if stream.len() <= end {
            break;
        }
        if stream[end] != 0xa5 {
            stream.remove(0);
            continue;
        }

        for index in 0..audio_count {
            let offset = 3 + index * 125;
            if stream[offset + 6] == 0x55 && stream[offset + 10] == 0x10 {
                stats.status_frames += 1;
            }
            let seq = stream[offset + 12];
            if let Some(prev) = *last_seq {
                let delta = seq.wrapping_sub(prev);
                if delta > 1 && delta <= 5 {
                    for _ in 0..(delta - 1) {
                        let mut pcm = [0.0f32; LC3_FRAME_SAMPLES];
                        if decoder.decode(None, &mut pcm) {
                            pacer.push(&pcm);
                        }
                    }
                }
            }
            *last_seq = Some(seq);

            let frame = &stream[offset + 13..offset + 13 + LC3_FRAME_BYTES];
            let mut pcm = [0.0f32; LC3_FRAME_SAMPLES];
            if decoder.decode(Some(frame), &mut pcm) {
                pacer.push(&pcm);
                stats.audio_frames += 1;
            }
        }
        stream.drain(..=end);
    }
    if stream.len() > 64 * 1024 {
        let drop_n = stream.len() - 4096;
        stream.drain(..drop_n);
    }
    stats
}

fn resolve_address(explicit: Option<&str>) -> Option<String> {
    if let Some(addr) = explicit {
        return Some(addr.to_string());
    }
    ble::find_connected_dji_address(true)
}

pub fn run_bt_audio(explicit_address: Option<String>) -> Result<(), String> {
    let pipe_path = std::env::var("DJI_MIC_BT_AUDIO_PIPE")
        .unwrap_or_else(|_| default_bt_audio_pipe());
    ensure_fifo(&pipe_path)?;
    eprintln!(
        "dji-mic bt-audio: 48 kHz LC3plus bridge started (pipe {pipe_path})"
    );

    let mut last_error = String::new();
    let mut last_error_at: Option<Instant> = None;
    let mut report_error = |msg: String| {
        let now = Instant::now();
        let due = last_error_at
            .map(|t| now.duration_since(t) >= Duration::from_secs(10))
            .unwrap_or(true);
        if msg != last_error || due {
            eprintln!("dji-mic bt-audio: {msg}");
            last_error = msg;
            last_error_at = Some(now);
        }
    };

    loop {
        let Some(address) = resolve_address(explicit_address.as_deref()) else {
            report_error(
                "waiting for a connected DJI Mic Bluetooth transmitter (pair/connect it in Bluetooth settings)".to_string(),
            );
            std::thread::sleep(Duration::from_millis(1000));
            continue;
        };
        let rfcomm_fd = match open_rfcomm(&address, RFCOMM_CHANNEL) {
            Ok(fd) => fd,
            Err(e) => {
                report_error(e);
                std::thread::sleep(Duration::from_millis(1000));
                continue;
            }
        };
        let Some(mut decoder) = Lc3Decoder::new() else {
            unsafe { libc::close(rfcomm_fd) };
            return Err("Failed to initialise LC3plus decoder".to_string());
        };
        eprintln!("dji-mic bt-audio: RFCOMM CH12 connected to {address}");

        let mut fifo_fd = open_fifo(&pipe_path).unwrap_or(-1);
        let mut stream: Vec<u8> = Vec::new();
        let mut pacer = PcmPacer::new();
        let mut last_seq: Option<u8> = None;

        loop {
            if fifo_fd < 0 {
                fifo_fd = open_fifo(&pipe_path).unwrap_or(-1);
            }
            let mut pfd = libc::pollfd {
                fd: rfcomm_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe { libc::poll(&mut pfd, 1, 80) };
            if pr < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                report_error(format!("RFCOMM poll failed: {err}"));
                break;
            }
            if pr > 0 {
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                    && (pfd.revents & libc::POLLIN) == 0
                {
                    break;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    let mut buf = [0u8; 8192];
                    let n = unsafe {
                        libc::recv(
                            rfcomm_fd,
                            buf.as_mut_ptr() as *mut c_void,
                            buf.len(),
                            0,
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    stream.extend_from_slice(&buf[..n as usize]);
                    let _stats =
                        pump_rfcomm_stream(&mut stream, &mut decoder, &mut last_seq, &mut pacer);
                }
            }
            pacer.emit(&mut fifo_fd);
        }

        unsafe { libc::close(rfcomm_fd) };
        if fifo_fd >= 0 {
            unsafe { libc::close(fifo_fd) };
        }
        report_error(format!("RFCOMM CH12 disconnected from {address}; retrying"));
        std::thread::sleep(Duration::from_millis(700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mac_bytes_reverses_bluetooth_order() {
        let b = parse_mac_bytes("EC:72:F7:9B:8E:64").unwrap();
        assert_eq!(b, [0x64, 0x8E, 0x9B, 0xF7, 0x72, 0xEC]);
        assert!(parse_mac_bytes("not-a-mac").is_none());
    }

    #[test]
    fn test_lc3_decoder_supports_48k_5ms_and_plc() {
        let mut dec = Lc3Decoder::new().expect("LC3 decoder should initialize");
        let mut pcm = [0.0f32; LC3_FRAME_SAMPLES];
        assert!(dec.decode(None, &mut pcm));
    }

    #[test]
    fn test_pcm_pacer_primes_and_caps_drift_backlog() {
        let mut pacer = PcmPacer::new();
        let silence = [0.0f32; LC3_FRAME_SAMPLES];
        assert!(!pacer.primed);
        while !pacer.primed {
            pacer.push(&silence);
        }
        assert!(pacer.buf.len() >= PCM_PRIME_BYTES);
        for _ in 0..200 {
            pacer.push(&silence);
        }
        assert!(pacer.buf.len() <= PCM_MAX_FILL_BYTES);
    }

    #[test]
    fn test_rfcomm_stream_rejects_garbage_and_handles_empty_frame() {
        let mut dec = Lc3Decoder::new().unwrap();
        let mut last_seq = None;
        let mut pacer = PcmPacer::new();
        // Header: audioCount=0, payloadLen=0 -> end=3, terminator 0xA5.
        let mut stream = vec![0xAA, 0x00, 0x00, 0xA5, 0x11, 0x22];
        let stats = pump_rfcomm_stream(&mut stream, &mut dec, &mut last_seq, &mut pacer);
        assert_eq!(stats.audio_frames, 0);
        assert_eq!(stream, vec![0x11, 0x22]);
    }
}

