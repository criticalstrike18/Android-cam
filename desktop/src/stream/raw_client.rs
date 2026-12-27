use std::io::{BufRead, BufReader, Read};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::stream::rtsp_client::RtspCodec;

pub const RAW_MAGIC: &[u8; 4] = b"AWAV";
pub const RAW_VERSION: u8 = 1;

pub const RAW_FLAG_CONFIG: u8 = 0x01;
pub const RAW_FLAG_KEYFRAME: u8 = 0x02;
pub const RAW_FLAG_ROTATION_CHANGED: u8 = 0x04;

pub const MAX_RAW_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[cfg(windows)]
fn set_low_latency_socket(stream: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    unsafe {
        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const i8,
                optlen: i32,
            ) -> i32;
        }
        const SOL_SOCKET: i32 = 0xffff;
        const SO_RCVBUF: i32 = 0x1002;
        let size: i32 = 1024 * 1024; // Holds full 4K30 IDR bursts cleanly without socket stall
        let s = stream.as_raw_socket() as usize;
        let _ = setsockopt(
            s,
            SOL_SOCKET,
            SO_RCVBUF,
            &size as *const _ as *const i8,
            std::mem::size_of::<i32>() as i32,
        );
    }
}

#[cfg(windows)]
fn socket_bytes_available(stream: &TcpStream) -> usize {
    use std::os::windows::io::AsRawSocket;
    unsafe {
        #[link(name = "ws2_32")]
        extern "system" {
            fn ioctlsocket(s: usize, cmd: i32, argp: *mut u32) -> i32;
        }
        // FIONREAD = _IOR('f', 127, u_long)
        const FIONREAD: i32 = 0x4004_667f;
        let mut avail: u32 = 0;
        let s = stream.as_raw_socket() as usize;
        if ioctlsocket(s, FIONREAD, &mut avail) == 0 {
            avail as usize
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
fn socket_bytes_available(_stream: &TcpStream) -> usize {
    0
}

#[cfg(not(windows))]
fn set_low_latency_socket(_stream: &TcpStream) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionHeader {
    pub codec: RtspCodec,
    pub rotation_deg: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub pts_us: u64,
    pub flags: u8,
    pub rotation_deg: u16,
    pub size: usize,
}

pub fn rotation_code_to_deg(code: u8) -> u16 {
    match code & 0x03 {
        1 => 90,
        2 => 180,
        3 => 270,
        _ => 0,
    }
}

pub fn parse_session_header(hdr: &[u8; 12]) -> Result<SessionHeader, String> {
    if &hdr[0..4] != RAW_MAGIC {
        return Err(format!("Invalid AWAV magic: {:?}", &hdr[0..4]));
    }
    let ver = hdr[4];
    if ver != RAW_VERSION {
        return Err(format!("Unsupported AWAV protocol version: {ver}"));
    }
    let codec = match hdr[5] {
        0 => RtspCodec::H264,
        1 => RtspCodec::H265,
        other => return Err(format!("Unknown codec byte: {other}")),
    };
    let rotation_deg = rotation_code_to_deg(hdr[6]);
    let width = u16::from_be_bytes([hdr[8], hdr[9]]);
    let height = u16::from_be_bytes([hdr[10], hdr[11]]);
    if width == 0 || height == 0 {
        return Err(format!("Invalid stream dimensions: {width}x{height}"));
    }
    Ok(SessionHeader {
        codec,
        rotation_deg,
        width,
        height,
    })
}

pub fn parse_frame_header(hdr: &[u8; 16]) -> Result<FrameHeader, String> {
    let pts_us = u64::from_be_bytes([
        hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
    ]);
    let flags = hdr[8];
    let rotation_deg = rotation_code_to_deg(hdr[9]);
    let size = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    if size == 0 || size > MAX_RAW_FRAME_BYTES {
        return Err(format!("Invalid raw frame size: {size}"));
    }
    Ok(FrameHeader {
        pts_us,
        flags,
        rotation_deg,
        size,
    })
}

/// Splits an Annex-B byte stream (containing 00 00 01 or 00 00 00 01 start codes)
/// into individual Annex-B NALUs (each keeping a 4-byte start code prefix).
pub fn split_annexb_nalus(data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if i + 4 <= data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            starts.push((i, 4));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        return if data.is_empty() { Vec::new() } else { vec![data.to_vec()] };
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (pos, sc_len) = starts[idx];
        let payload_start = pos + sc_len;
        let end = if idx + 1 < starts.len() { starts[idx + 1].0 } else { data.len() };
        if payload_start < end {
            let mut nalu = Vec::with_capacity(4 + (end - payload_start));
            nalu.extend_from_slice(&[0, 0, 0, 1]);
            nalu.extend_from_slice(&data[payload_start..end]);
            out.push(nalu);
        }
    }
    out
}

pub struct RawFrame {
    pub pts_us: u64,
    pub flags: u8,
    pub rotation_deg: u16,
    pub data: Vec<u8>,
}

impl RawFrame {
    pub fn is_config(&self) -> bool {
        (self.flags & RAW_FLAG_CONFIG) != 0
    }

    pub fn is_keyframe(&self) -> bool {
        (self.flags & RAW_FLAG_KEYFRAME) != 0
    }
}

pub struct RawStreamSession {
    reader: BufReader<TcpStream>,
    pub codec: RtspCodec,
    pub width: u16,
    pub height: u16,
    pub rotation_deg: u16,
    pub sps_pps: Vec<Vec<u8>>,
    pub last_pts_us: u64,
    pub frames_received: u64,
}

impl RawStreamSession {
    pub fn connect(host: &str, port: u16, connect_timeout: Duration) -> Result<Self, String> {
        let addr_str = format!("{host}:{port}");
        let sa = addr_str
            .to_socket_addrs()
            .map_err(|e| format!("Invalid address {addr_str}: {e}"))?
            .next()
            .ok_or_else(|| format!("Could not resolve {addr_str}"))?;

        let stream = TcpStream::connect_timeout(&sa, connect_timeout)
            .map_err(|e| format!("Raw TCP connect {addr_str}: {e}"))?;
        let _ = stream.set_nodelay(true);
        set_low_latency_socket(&stream);
        stream
            .set_read_timeout(Some(Duration::from_millis(1500)))
            .map_err(|e| e.to_string())?;

        let mut reader = BufReader::with_capacity(64 * 1024, stream);
        let mut hdr = [0u8; 12];
        reader
            .read_exact(&mut hdr)
            .map_err(|e| format!("AWAV header read failed: {e}"))?;
        let info = parse_session_header(&hdr)?;

        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(50)));

        Ok(Self {
            reader,
            codec: info.codec,
            width: info.width,
            height: info.height,
            rotation_deg: info.rotation_deg,
            sps_pps: Vec::new(),
            last_pts_us: 0,
            frames_received: 0,
        })
    }

    pub fn has_backlog(&self) -> bool {
        // Phone-side RawStreamServer already enforces a bounded 3-frame live-edge
        // queue and snaps slow clients to a keyframe; checking BufReader bytes (>8KB)
        // falsely triggers on normal 1080p/4K frames and drops preview updates.
        false
    }

    pub fn reader_buffer_len(&self) -> usize {
        0
    }

    /// Bytes already queued across `BufReader` and the OS TCP receive buffer.
    /// Used for live-edge catch-up without false-triggering on single large 4K frames.
    pub fn pending_bytes(&self) -> usize {
        self.reader.buffer().len() + socket_bytes_available(self.reader.get_ref())
    }

    /// Timeout-safe exact read: preserves already-read bytes if a read timeout
    /// fires mid-chunk so framing can never desynchronize.
    fn read_exact_timeout_safe(&mut self, buf: &mut [u8], allow_idle_timeout: bool) -> Result<bool, String> {
        let mut pos = 0;
        let mut retries = 0u32;
        while pos < buf.len() {
            match self.reader.read(&mut buf[pos..]) {
                Ok(0) => return Err("Raw stream EOF".to_string()),
                Ok(n) => {
                    pos += n;
                    retries = 0;
                }
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    if pos == 0 && allow_idle_timeout {
                        return Ok(false);
                    }
                    retries += 1;
                    if retries >= 20 {
                        return Err("Raw stream read timed out mid-frame".to_string());
                    }
                }
                Err(e) => return Err(format!("Raw stream read failed: {e}")),
            }
        }
        Ok(true)
    }

    pub fn read_next_frame(&mut self) -> Result<Option<RawFrame>, String> {
        let mut hdr = [0u8; 16];
        if !self.read_exact_timeout_safe(&mut hdr, true)? {
            return Ok(None);
        }

        let fh = parse_frame_header(&hdr)?;
        let mut data = vec![0u8; fh.size];
        self.read_exact_timeout_safe(&mut data, false)?;

        self.rotation_deg = fh.rotation_deg;
        self.last_pts_us = fh.pts_us;
        self.frames_received += 1;

        if (fh.flags & RAW_FLAG_CONFIG) != 0 {
            self.sps_pps = split_annexb_nalus(&data);
        }

        Ok(Some(RawFrame {
            pts_us: fh.pts_us,
            flags: fh.flags,
            rotation_deg: fh.rotation_deg,
            data,
        }))
    }

    #[allow(dead_code)]
    pub fn peek_buffered_len(&mut self) -> usize {
        self.reader.fill_buf().map(|b| b.len()).unwrap_or(0)
    }
}
