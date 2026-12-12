//! Pulse native protocol framing and tagstruct codec (protocol version 35).
//!
//! A packet is a 20-byte header of five big-endian `u32`s (`length`, `channel`, `offset_hi`,
//! `offset_lo`, `flags`) followed by `length` bytes of payload. Control packets use channel
//! `0xFFFF_FFFF`; their payload is a tagstruct: every value is a one-byte type tag followed by
//! its big-endian body.

use std::fmt;

/// Protocol version this client speaks; pipewire-pulse 1.6 and PulseAudio 15+ answer 35.
pub const PROTOCOL_VERSION: u32 = 35;
/// Channel of control packets.
pub const CONTROL_CHANNEL: u32 = u32::MAX;
/// "No index" in requests and replies (`PA_INVALID_INDEX`).
pub const NO_INDEX: u32 = u32::MAX;
/// Packet header size.
pub const HEADER_LEN: usize = 20;
/// Largest payload accepted from a server; libpulse allows the same.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
/// `PA_VOLUME_NORM`: 100 %.
pub const VOLUME_NORM: u32 = 0x10000;
/// `PA_VOLUME_MAX`: the largest valid channel volume.
pub const VOLUME_MAX: u32 = u32::MAX / 2;
/// Most channels a sample spec, channel map or cvolume may carry.
pub const CHANNELS_MAX: usize = 32;
/// Most entries of one property list (real ones have a few dozen).
pub const MAX_PROPLIST_ENTRIES: usize = 1024;

/// Command numbers (`pa_command_t`), checked against the frames `pactl` 17 sends to
/// pipewire-pulse 1.6.2.
pub mod cmd {
    pub const ERROR: u32 = 0;
    pub const REPLY: u32 = 2;
    pub const AUTH: u32 = 8;
    pub const SET_CLIENT_NAME: u32 = 9;
    pub const GET_SERVER_INFO: u32 = 20;
    pub const GET_SINK_INFO: u32 = 21;
    pub const GET_SINK_INFO_LIST: u32 = 22;
    pub const GET_SOURCE_INFO: u32 = 23;
    pub const GET_SOURCE_INFO_LIST: u32 = 24;
    pub const GET_SINK_INPUT_INFO: u32 = 29;
    pub const GET_SINK_INPUT_INFO_LIST: u32 = 30;
    pub const GET_SOURCE_OUTPUT_INFO: u32 = 31;
    pub const GET_SOURCE_OUTPUT_INFO_LIST: u32 = 32;
    pub const SUBSCRIBE: u32 = 35;
    pub const SET_SINK_VOLUME: u32 = 36;
    pub const SET_SINK_INPUT_VOLUME: u32 = 37;
    pub const SET_SOURCE_VOLUME: u32 = 38;
    pub const SET_SINK_MUTE: u32 = 39;
    pub const SET_SOURCE_MUTE: u32 = 40;
    pub const SET_DEFAULT_SINK: u32 = 44;
    pub const SET_DEFAULT_SOURCE: u32 = 45;
    pub const SUBSCRIBE_EVENT: u32 = 66;
    pub const MOVE_SINK_INPUT: u32 = 67;
    pub const MOVE_SOURCE_OUTPUT: u32 = 68;
    pub const SET_SINK_INPUT_MUTE: u32 = 69;
    pub const SET_SOURCE_OUTPUT_VOLUME: u32 = 98;
    pub const SET_SOURCE_OUTPUT_MUTE: u32 = 99;
}

/// `pa_subscription_mask_t` bits.
pub mod mask {
    pub const SINK: u32 = 0x0001;
    pub const SOURCE: u32 = 0x0002;
    pub const SINK_INPUT: u32 = 0x0004;
    pub const SOURCE_OUTPUT: u32 = 0x0008;
    pub const SERVER: u32 = 0x0080;
    pub const CARD: u32 = 0x0200;
}

/// Facility (`t & 0xF`) of a subscription event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facility {
    Sink,
    Source,
    SinkInput,
    SourceOutput,
    Module,
    Client,
    SampleCache,
    Server,
    Card,
    Other(u32),
}

impl Facility {
    pub fn from_event(t: u32) -> Self {
        match t & 0x0F {
            0 => Self::Sink,
            1 => Self::Source,
            2 => Self::SinkInput,
            3 => Self::SourceOutput,
            4 => Self::Module,
            5 => Self::Client,
            6 => Self::SampleCache,
            7 => Self::Server,
            9 => Self::Card,
            n => Self::Other(n),
        }
    }
}

/// Kind (`t & 0x30`) of a subscription event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    New,
    Change,
    Remove,
}

impl EventKind {
    pub fn from_event(t: u32) -> Self {
        match t & 0x30 {
            0x00 => Self::New,
            0x20 => Self::Remove,
            _ => Self::Change,
        }
    }
}

// Tagstruct type tags.
pub const TAG_STRING: u8 = b't';
pub const TAG_STRING_NULL: u8 = b'N';
pub const TAG_U32: u8 = b'L';
pub const TAG_U8: u8 = b'B';
pub const TAG_U64: u8 = b'R';
pub const TAG_S64: u8 = b'r';
pub const TAG_SAMPLE_SPEC: u8 = b'a';
pub const TAG_ARBITRARY: u8 = b'x';
pub const TAG_BOOLEAN_TRUE: u8 = b'1';
pub const TAG_BOOLEAN_FALSE: u8 = b'0';
pub const TAG_TIMEVAL: u8 = b'T';
pub const TAG_USEC: u8 = b'U';
pub const TAG_CHANNEL_MAP: u8 = b'm';
pub const TAG_CVOLUME: u8 = b'v';
pub const TAG_PROPLIST: u8 = b'P';
pub const TAG_VOLUME: u8 = b'V';
pub const TAG_FORMAT_INFO: u8 = b'f';

/// Why a payload could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// The payload ended inside a value.
    Truncated,
    /// Another type tag than the one asked for (`want`, `got`).
    Tag(u8, u8),
    /// A value is out of range (too many channels, an over-long field).
    Invalid(&'static str),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "truncated sound server packet"),
            Self::Tag(w, g) => write!(
                f,
                "unexpected field in sound server packet (wanted '{}', got '{}')",
                char::from(*w),
                char::from(*g)
            ),
            Self::Invalid(what) => write!(f, "invalid sound server packet: {what}"),
        }
    }
}

impl std::error::Error for WireError {}

pub type WireResult<T> = Result<T, WireError>;

/// Sample spec (`pa_sample_spec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SampleSpec {
    pub format: u8,
    pub channels: u8,
    pub rate: u32,
}

/// Property list: keys with raw values. String values carry a trailing NUL on the wire; [`get`]
/// strips it.
///
/// [`get`]: Proplist::get
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Proplist(pub Vec<(String, Vec<u8>)>);

impl Proplist {
    /// String value of `key` (`None` when missing or not valid UTF-8).
    pub fn get(&self, key: &str) -> Option<&str> {
        let raw = &self.0.iter().find(|(k, _)| k == key)?.1;
        let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
        std::str::from_utf8(raw).ok()
    }

    /// String value of `key`, `""` when missing.
    pub fn str(&self, key: &str) -> &str {
        self.get(key).unwrap_or("")
    }

    /// Set a string value (stored with its NUL, as libpulse does).
    pub fn set(&mut self, key: &str, value: &str) {
        let mut v = value.as_bytes().to_vec();
        v.push(0);
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| k == key) {
            slot.1 = v;
        } else {
            self.0.push((key.to_string(), v));
        }
    }

    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let mut p = Self::default();
        for (k, v) in pairs {
            p.set(k, v);
        }
        p
    }
}

/// Format info (`pa_format_info`): encoding + properties.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FormatInfo {
    pub encoding: u8,
    pub props: Proplist,
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Builds one tagstruct payload.
#[derive(Debug, Clone, Default)]
pub struct TagWriter {
    buf: Vec<u8>,
}

impl TagWriter {
    pub fn new() -> Self {
        Self { buf: Vec::with_capacity(64) }
    }

    /// A command payload: command number, then the request tag.
    pub fn command(command: u32, tag: u32) -> Self {
        let mut w = Self::new();
        w.u32(command).u32(tag);
        w
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.push(TAG_U32);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(TAG_U8);
        self.buf.push(v);
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.push(TAG_U64);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn usec(&mut self, v: u64) -> &mut Self {
        self.buf.push(TAG_USEC);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn volume(&mut self, v: u32) -> &mut Self {
        self.buf.push(TAG_VOLUME);
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.buf.push(if v { TAG_BOOLEAN_TRUE } else { TAG_BOOLEAN_FALSE });
        self
    }

    /// A string, or the null string for `None`. Interior NULs are cut off (the wire format has
    /// no way to carry them).
    pub fn string(&mut self, v: Option<&str>) -> &mut Self {
        match v {
            Some(s) => {
                self.buf.push(TAG_STRING);
                let s = s.split('\0').next().unwrap_or("");
                self.buf.extend_from_slice(s.as_bytes());
                self.buf.push(0);
            }
            None => self.buf.push(TAG_STRING_NULL),
        }
        self
    }

    pub fn arbitrary(&mut self, v: &[u8]) -> &mut Self {
        self.buf.push(TAG_ARBITRARY);
        self.buf.extend_from_slice(&(v.len() as u32).to_be_bytes());
        self.buf.extend_from_slice(v);
        self
    }

    pub fn sample_spec(&mut self, s: SampleSpec) -> &mut Self {
        self.buf.push(TAG_SAMPLE_SPEC);
        self.buf.push(s.format);
        self.buf.push(s.channels);
        self.buf.extend_from_slice(&s.rate.to_be_bytes());
        self
    }

    pub fn channel_map(&mut self, map: &[u8]) -> &mut Self {
        self.buf.push(TAG_CHANNEL_MAP);
        self.buf.push(map.len().min(CHANNELS_MAX) as u8);
        self.buf.extend(map.iter().take(CHANNELS_MAX));
        self
    }

    pub fn cvolume(&mut self, vols: &[u32]) -> &mut Self {
        self.buf.push(TAG_CVOLUME);
        self.buf.push(vols.len().min(CHANNELS_MAX) as u8);
        for v in vols.iter().take(CHANNELS_MAX) {
            self.buf.extend_from_slice(&v.to_be_bytes());
        }
        self
    }

    pub fn proplist(&mut self, p: &Proplist) -> &mut Self {
        self.buf.push(TAG_PROPLIST);
        for (k, v) in &p.0 {
            self.string(Some(k));
            self.u32(v.len() as u32);
            self.arbitrary(v);
        }
        self.string(None);
        self
    }

    pub fn format_info(&mut self, f: &FormatInfo) -> &mut Self {
        self.buf.push(TAG_FORMAT_INFO);
        self.u8(f.encoding);
        self.proplist(&f.props);
        self
    }

    pub fn payload(&self) -> &[u8] {
        &self.buf
    }

    /// Header + payload, ready to send on the control channel.
    pub fn into_frame(self) -> Vec<u8> {
        frame(&self.buf)
    }
}

/// Header + payload for the control channel.
pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&CONTROL_CHANNEL.to_be_bytes());
    out.extend_from_slice(&[0; 12]);
    out.extend_from_slice(payload);
    out
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Reads one tagstruct payload front to back.
#[derive(Debug, Clone)]
pub struct TagReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> TagReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> WireResult<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(WireError::Truncated)?;
        let s = self.data.get(self.pos..end).ok_or(WireError::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    fn tag(&mut self, want: u8) -> WireResult<()> {
        let got = *self.data.get(self.pos).ok_or(WireError::Truncated)?;
        if got != want {
            return Err(WireError::Tag(want, got));
        }
        self.pos += 1;
        Ok(())
    }

    fn be32(&mut self) -> WireResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn be64(&mut self) -> WireResult<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    /// The type tag of the next value, without consuming it.
    pub fn peek_tag(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    pub fn u32(&mut self) -> WireResult<u32> {
        self.tag(TAG_U32)?;
        self.be32()
    }

    pub fn u8(&mut self) -> WireResult<u8> {
        self.tag(TAG_U8)?;
        Ok(self.take(1)?[0])
    }

    pub fn u64(&mut self) -> WireResult<u64> {
        self.tag(TAG_U64)?;
        self.be64()
    }

    pub fn s64(&mut self) -> WireResult<i64> {
        self.tag(TAG_S64)?;
        Ok(self.be64()? as i64)
    }

    pub fn usec(&mut self) -> WireResult<u64> {
        self.tag(TAG_USEC)?;
        self.be64()
    }

    pub fn volume(&mut self) -> WireResult<u32> {
        self.tag(TAG_VOLUME)?;
        self.be32()
    }

    pub fn timeval(&mut self) -> WireResult<(u32, u32)> {
        self.tag(TAG_TIMEVAL)?;
        Ok((self.be32()?, self.be32()?))
    }

    pub fn bool(&mut self) -> WireResult<bool> {
        match self.peek_tag() {
            Some(TAG_BOOLEAN_TRUE) => {
                self.pos += 1;
                Ok(true)
            }
            Some(TAG_BOOLEAN_FALSE) => {
                self.pos += 1;
                Ok(false)
            }
            Some(t) => Err(WireError::Tag(TAG_BOOLEAN_TRUE, t)),
            None => Err(WireError::Truncated),
        }
    }

    /// A string (`None` for the null string). Invalid UTF-8 is replaced, not refused.
    pub fn string(&mut self) -> WireResult<Option<String>> {
        match self.peek_tag() {
            Some(TAG_STRING_NULL) => {
                self.pos += 1;
                Ok(None)
            }
            Some(TAG_STRING) => {
                self.pos += 1;
                let rest = self.data.get(self.pos..).ok_or(WireError::Truncated)?;
                let n = rest.iter().position(|&b| b == 0).ok_or(WireError::Truncated)?;
                let s = String::from_utf8_lossy(&rest[..n]).into_owned();
                self.pos += n + 1;
                Ok(Some(s))
            }
            Some(t) => Err(WireError::Tag(TAG_STRING, t)),
            None => Err(WireError::Truncated),
        }
    }

    /// A string; the null string reads as `""`.
    pub fn string_or_empty(&mut self) -> WireResult<String> {
        Ok(self.string()?.unwrap_or_default())
    }

    pub fn arbitrary(&mut self) -> WireResult<&'a [u8]> {
        self.tag(TAG_ARBITRARY)?;
        let n = self.be32()? as usize;
        if n > MAX_PAYLOAD {
            return Err(WireError::Invalid("arbitrary field too long"));
        }
        self.take(n)
    }

    pub fn sample_spec(&mut self) -> WireResult<SampleSpec> {
        self.tag(TAG_SAMPLE_SPEC)?;
        let b = self.take(2)?;
        let (format, channels) = (b[0], b[1]);
        let rate = self.be32()?;
        if channels as usize > CHANNELS_MAX {
            return Err(WireError::Invalid("too many channels"));
        }
        Ok(SampleSpec { format, channels, rate })
    }

    pub fn channel_map(&mut self) -> WireResult<Vec<u8>> {
        self.tag(TAG_CHANNEL_MAP)?;
        let n = self.take(1)?[0] as usize;
        if n > CHANNELS_MAX {
            return Err(WireError::Invalid("too many channels"));
        }
        Ok(self.take(n)?.to_vec())
    }

    pub fn cvolume(&mut self) -> WireResult<Vec<u32>> {
        self.tag(TAG_CVOLUME)?;
        let n = self.take(1)?[0] as usize;
        if n > CHANNELS_MAX {
            return Err(WireError::Invalid("too many channels"));
        }
        (0..n).map(|_| self.be32()).collect()
    }

    pub fn proplist(&mut self) -> WireResult<Proplist> {
        self.tag(TAG_PROPLIST)?;
        let mut out = Vec::new();
        while let Some(key) = self.string()? {
            if out.len() >= MAX_PROPLIST_ENTRIES {
                return Err(WireError::Invalid("too many properties"));
            }
            let len = self.u32()? as usize;
            let val = self.arbitrary()?;
            if val.len() != len {
                return Err(WireError::Invalid("property length mismatch"));
            }
            out.push((key, val.to_vec()));
        }
        Ok(Proplist(out))
    }

    pub fn format_info(&mut self) -> WireResult<FormatInfo> {
        self.tag(TAG_FORMAT_INFO)?;
        let encoding = self.u8()?;
        let props = self.proplist()?;
        Ok(FormatInfo { encoding, props })
    }
}

// ---------------------------------------------------------------------------
// Frame splitting
// ---------------------------------------------------------------------------

/// Most bytes a [`FrameBuf`] holds at once: one frame of the largest size.
pub const MAX_BUFFERED: usize = HEADER_LEN + MAX_PAYLOAD;

/// Collects bytes from a stream socket and hands out complete control payloads.
///
/// Packets are taken from a read cursor; the consumed head is dropped only once it is at least
/// as long as what is left, so a burst of small packets costs linear time, not a shift each.
#[derive(Debug, Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
    start: usize,
}

impl FrameBuf {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes read from the socket; refused past [`MAX_BUFFERED`] (read at most
    /// [`FrameBuf::room`]).
    pub fn extend(&mut self, data: &[u8]) -> WireResult<()> {
        if data.len() > self.room() {
            return Err(WireError::Invalid("receive buffer full"));
        }
        self.compact();
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Bytes that may still be appended.
    pub fn room(&self) -> usize {
        MAX_BUFFERED.saturating_sub(self.pending())
    }

    /// Bytes waiting for the rest of their packet.
    pub fn pending(&self) -> usize {
        self.buf.len() - self.start
    }

    fn compact(&mut self) {
        if self.start == 0 {
            return;
        }
        if self.start >= self.pending() {
            self.buf.drain(..self.start);
            self.start = 0;
        }
    }

    /// The next complete packet: `(channel, payload)`. A header announcing more than
    /// [`MAX_PAYLOAD`] is an error (the stream is broken beyond repair).
    pub fn next_packet(&mut self) -> WireResult<Option<(u32, Vec<u8>)>> {
        let b = &self.buf[self.start..];
        if b.len() < HEADER_LEN {
            return Ok(None);
        }
        let len = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if len > MAX_PAYLOAD {
            return Err(WireError::Invalid("packet too large"));
        }
        if b.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let ch = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        let payload = b[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.start += HEADER_LEN + len;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        Ok(Some((ch, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_auth_request_bytes() {
        // AUTH, tag 0, version 35 without shm/memfd, 4-byte stand-in cookie.
        let mut w = TagWriter::command(cmd::AUTH, 0);
        w.u32(PROTOCOL_VERSION).arbitrary(&[1, 2, 3, 4]);
        let f = w.into_frame();
        let want: Vec<u8> = [
            &[0, 0, 0, 24][..],
            &[0xFF; 4],
            &[0; 12],
            &[b'L', 0, 0, 0, 8],
            &[b'L', 0, 0, 0, 0],
            &[b'L', 0, 0, 0, 35],
            &[b'x', 0, 0, 0, 4, 1, 2, 3, 4],
        ]
        .concat();
        assert_eq!(f, want);
    }

    #[test]
    fn golden_set_sink_mute_bytes() {
        let mut w = TagWriter::command(cmd::SET_SINK_MUTE, 7);
        w.u32(NO_INDEX).string(Some("spk")).bool(true);
        assert_eq!(
            w.payload(),
            [
                &[b'L', 0, 0, 0, 39][..],
                &[b'L', 0, 0, 0, 7],
                &[b'L', 0xFF, 0xFF, 0xFF, 0xFF],
                b"tspk\0",
                b"1",
            ]
            .concat()
            .as_slice()
        );
    }

    #[test]
    fn every_type_round_trips() {
        let props = Proplist::from_pairs(&[("application.name", "Плеєр"), ("a", "")]);
        let fmt = FormatInfo { encoding: 1, props: Proplist::from_pairs(&[("format.rate", "48000")]) };
        let mut w = TagWriter::new();
        w.u32(0xDEAD_BEEF)
            .u8(9)
            .u64(1 << 40)
            .usec(12345)
            .volume(VOLUME_NORM)
            .bool(true)
            .bool(false)
            .string(Some("їжак"))
            .string(None)
            .arbitrary(b"\x00\x01")
            .sample_spec(SampleSpec { format: 5, channels: 2, rate: 48000 })
            .channel_map(&[1, 2])
            .cvolume(&[0x8000, 0x10000])
            .proplist(&props)
            .format_info(&fmt);
        let mut r = TagReader::new(w.payload());
        assert_eq!(r.u32(), Ok(0xDEAD_BEEF));
        assert_eq!(r.u8(), Ok(9));
        assert_eq!(r.u64(), Ok(1 << 40));
        assert_eq!(r.usec(), Ok(12345));
        assert_eq!(r.volume(), Ok(VOLUME_NORM));
        assert_eq!(r.bool(), Ok(true));
        assert_eq!(r.bool(), Ok(false));
        assert_eq!(r.string(), Ok(Some("їжак".into())));
        assert_eq!(r.string(), Ok(None));
        assert_eq!(r.arbitrary(), Ok(&b"\x00\x01"[..]));
        assert_eq!(r.sample_spec(), Ok(SampleSpec { format: 5, channels: 2, rate: 48000 }));
        assert_eq!(r.channel_map(), Ok(vec![1, 2]));
        assert_eq!(r.cvolume(), Ok(vec![0x8000, 0x10000]));
        let p = r.proplist().unwrap();
        assert_eq!(p.get("application.name"), Some("Плеєр"));
        assert_eq!(p.get("a"), Some(""));
        assert_eq!(p.get("missing"), None);
        assert_eq!(r.format_info(), Ok(fmt));
        assert!(r.eof());
    }

    #[test]
    fn hostile_payloads_error_instead_of_panicking() {
        assert_eq!(TagReader::new(b"").u32(), Err(WireError::Truncated));
        assert_eq!(TagReader::new(b"L\0\0").u32(), Err(WireError::Truncated));
        assert_eq!(TagReader::new(b"tabc").string(), Err(WireError::Truncated));
        assert_eq!(TagReader::new(b"B\x05").u32(), Err(WireError::Tag(b'L', b'B')));
        assert!(TagReader::new(b"v\x40").cvolume().is_err());
        assert!(TagReader::new(b"x\xff\xff\xff\xff").arbitrary().is_err());
        // Declared property length differs from the arbitrary block.
        assert!(TagReader::new(b"Ptk\0L\0\0\0\x05x\0\0\0\x01aN").proplist().is_err());
        // Every prefix of a valid payload fails cleanly.
        let mut w = TagWriter::new();
        w.proplist(&Proplist::from_pairs(&[("k", "v")])).cvolume(&[1, 2]).string(Some("s"));
        let full = w.payload().to_vec();
        for n in 0..full.len() {
            let mut r = TagReader::new(&full[..n]);
            let ok = r.proplist().and_then(|_| r.cvolume()).and_then(|_| r.string());
            assert!(ok.is_err(), "prefix {n}");
        }
    }

    #[test]
    fn frames_split_across_reads_and_glued_together() {
        let a = TagWriter::command(cmd::REPLY, 1).into_frame();
        let b = TagWriter::command(cmd::REPLY, 2).into_frame();
        let all = [a.clone(), b.clone()].concat();
        let mut fb = FrameBuf::new();
        for chunk in all.chunks(3) {
            fb.extend(chunk).unwrap();
        }
        let (ch, p1) = fb.next_packet().unwrap().unwrap();
        assert_eq!(ch, CONTROL_CHANNEL);
        assert_eq!(&p1, &a[HEADER_LEN..]);
        let (_, p2) = fb.next_packet().unwrap().unwrap();
        assert_eq!(&p2, &b[HEADER_LEN..]);
        assert_eq!(fb.next_packet(), Ok(None));
        let mut huge = FrameBuf::new();
        huge.extend(&[0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(huge.next_packet().is_err());
    }

    #[test]
    fn many_small_packets_are_linear_and_the_buffer_is_capped() {
        let one = TagWriter::command(cmd::REPLY, 1).into_frame();
        let n = 200_000;
        let burst = one.repeat(n);
        let mut fb = FrameBuf::new();
        let t = std::time::Instant::now();
        for chunk in burst.chunks(64 * 1024) {
            fb.extend(chunk).unwrap();
            while fb.next_packet().unwrap().is_some() {}
        }
        assert_eq!(fb.pending(), 0);
        // A shift per packet would move gigabytes here.
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?}", t.elapsed());

        // Never more than one largest frame is held.
        let mut fb = FrameBuf::new();
        let mut hdr = vec![0u8; HEADER_LEN];
        hdr[..4].copy_from_slice(&(MAX_PAYLOAD as u32).to_be_bytes());
        fb.extend(&hdr).unwrap();
        assert_eq!(fb.room(), MAX_PAYLOAD);
        fb.extend(&vec![0u8; MAX_PAYLOAD]).unwrap();
        assert!(fb.extend(&[0]).is_err(), "nothing past one frame");
        assert_eq!(fb.next_packet().unwrap().map(|(_, p)| p.len()), Some(MAX_PAYLOAD));
        assert_eq!(fb.room(), MAX_BUFFERED);
    }

    #[test]
    fn event_facility_and_kind() {
        assert_eq!(Facility::from_event(0x10), Facility::Sink);
        assert_eq!(EventKind::from_event(0x10), EventKind::Change);
        assert_eq!(Facility::from_event(0x02), Facility::SinkInput);
        assert_eq!(EventKind::from_event(0x02), EventKind::New);
        assert_eq!(Facility::from_event(0x23), Facility::SourceOutput);
        assert_eq!(EventKind::from_event(0x23), EventKind::Remove);
        assert_eq!(Facility::from_event(0x17), Facility::Server);
        assert_eq!(Facility::from_event(0x09), Facility::Card);
    }
}
