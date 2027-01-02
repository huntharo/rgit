//! RFC 9113 HTTP/2 binary frame codec and strict wire validation.

pub(super) const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
pub(super) const HEADER_LEN: usize = 9;
pub(super) const DEFAULT_MAX_FRAME_SIZE: u32 = 16_384;
pub(super) const MAX_ALLOWED_FRAME_SIZE: u32 = 16_777_215;
pub(super) const MAX_WINDOW_SIZE: u32 = 0x7fff_ffff;
pub(super) const DEFAULT_INITIAL_WINDOW_SIZE: u32 = 65_535;

/// Frame types (RFC 9113 §6).
pub(super) const FRAME_DATA: u8 = 0x0;
pub(super) const FRAME_HEADERS: u8 = 0x1;
pub(super) const FRAME_PRIORITY: u8 = 0x2;
pub(super) const FRAME_RST_STREAM: u8 = 0x3;
pub(super) const FRAME_SETTINGS: u8 = 0x4;
pub(super) const FRAME_PUSH_PROMISE: u8 = 0x5;
pub(super) const FRAME_PING: u8 = 0x6;
pub(super) const FRAME_GOAWAY: u8 = 0x7;
pub(super) const FRAME_WINDOW_UPDATE: u8 = 0x8;
pub(super) const FRAME_CONTINUATION: u8 = 0x9;

/// Frame flags.
pub(super) const FLAG_END_STREAM: u8 = 0x1;
pub(super) const FLAG_ACK: u8 = 0x1;
pub(super) const FLAG_END_HEADERS: u8 = 0x4;
pub(super) const FLAG_PADDED: u8 = 0x8;
pub(super) const FLAG_PRIORITY: u8 = 0x20;

/// Settings identifiers (RFC 9113 §6.5.2).
pub(super) const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
pub(super) const SETTINGS_ENABLE_PUSH: u16 = 0x2;
pub(super) const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub(super) const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
pub(super) const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
pub(super) const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

/// Error codes (RFC 9113 §7).
pub(super) const ERR_NO_ERROR: u32 = 0x0;
pub(super) const ERR_PROTOCOL_ERROR: u32 = 0x1;
pub(super) const ERR_FLOW_CONTROL_ERROR: u32 = 0x3;
pub(super) const ERR_FRAME_SIZE_ERROR: u32 = 0x6;
pub(super) const ERR_REFUSED_STREAM: u32 = 0x7;
pub(super) const ERR_CANCEL: u32 = 0x8;
pub(super) const ERR_HTTP_1_1_REQUIRED: u32 = 0xd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameHeader {
    pub(super) length: u32,
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) stream_id: u32,
}

impl FrameHeader {
    pub(super) fn decode(bytes: [u8; HEADER_LEN]) -> Self {
        let length = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        let kind = bytes[3];
        let flags = bytes[4];
        let stream_id = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) & 0x7fff_ffff;
        Self {
            length,
            kind,
            flags,
            stream_id,
        }
    }

    pub(super) fn encode(self) -> [u8; HEADER_LEN] {
        let sid = (self.stream_id & 0x7fff_ffff).to_be_bytes();
        [
            ((self.length >> 16) & 0xff) as u8,
            ((self.length >> 8) & 0xff) as u8,
            (self.length & 0xff) as u8,
            self.kind,
            self.flags,
            sid[0],
            sid[1],
            sid[2],
            sid[3],
        ]
    }
}

pub(super) fn write_frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    let header = FrameHeader {
        length: payload.len() as u32,
        kind,
        flags,
        stream_id,
    };
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(payload);
}

pub(super) fn write_settings(out: &mut Vec<u8>, pairs: &[(u16, u32)]) {
    let mut payload = Vec::with_capacity(pairs.len() * 6);
    for &(id, val) in pairs {
        payload.extend_from_slice(&id.to_be_bytes());
        payload.extend_from_slice(&val.to_be_bytes());
    }
    write_frame(out, FRAME_SETTINGS, 0, 0, &payload);
}

pub(super) fn write_settings_ack(out: &mut Vec<u8>) {
    write_frame(out, FRAME_SETTINGS, FLAG_ACK, 0, &[]);
}

pub(super) fn write_window_update(out: &mut Vec<u8>, stream_id: u32, increment: u32) {
    debug_assert!(increment > 0 && increment <= MAX_WINDOW_SIZE);
    let payload = (increment & 0x7fff_ffff).to_be_bytes();
    write_frame(out, FRAME_WINDOW_UPDATE, 0, stream_id, &payload);
}

pub(super) fn write_ping_ack(out: &mut Vec<u8>, opaque: [u8; 8]) {
    write_frame(out, FRAME_PING, FLAG_ACK, 0, &opaque);
}

pub(super) fn write_rst_stream(out: &mut Vec<u8>, stream_id: u32, error_code: u32) {
    write_frame(
        out,
        FRAME_RST_STREAM,
        0,
        stream_id,
        &error_code.to_be_bytes(),
    );
}

pub(super) fn write_goaway(out: &mut Vec<u8>, last_stream_id: u32, error_code: u32) {
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    payload[4..8].copy_from_slice(&error_code.to_be_bytes());
    write_frame(out, FRAME_GOAWAY, 0, 0, &payload);
}

/// Write a HEADERS block, splitting into CONTINUATION frames if it exceeds `max_frame_size`.
pub(super) fn write_headers_block(
    out: &mut Vec<u8>,
    stream_id: u32,
    block: &[u8],
    end_stream: bool,
    max_frame_size: usize,
) {
    let chunk_size = max_frame_size.max(DEFAULT_MAX_FRAME_SIZE as usize);
    if block.len() <= chunk_size {
        let flags = FLAG_END_HEADERS | if end_stream { FLAG_END_STREAM } else { 0 };
        write_frame(out, FRAME_HEADERS, flags, stream_id, block);
        return;
    }
    let mut chunks = block.chunks(chunk_size).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        let (kind, mut flags) = if first {
            first = false;
            (FRAME_HEADERS, if end_stream { FLAG_END_STREAM } else { 0 })
        } else {
            (FRAME_CONTINUATION, 0)
        };
        if last {
            flags |= FLAG_END_HEADERS;
        }
        write_frame(out, kind, flags, stream_id, chunk);
    }
}

/// Strip RFC 9113 padding from a DATA or HEADERS payload.
pub(super) fn strip_padding(payload: &[u8], padded: bool) -> Result<&[u8], u32> {
    if !padded {
        return Ok(payload);
    }
    let (&pad_len, rest) = payload.split_first().ok_or(ERR_PROTOCOL_ERROR)?;
    let pad = usize::from(pad_len);
    if pad > rest.len() {
        return Err(ERR_PROTOCOL_ERROR);
    }
    Ok(&rest[..rest.len() - pad])
}

/// Parse a HEADERS payload into its header-block fragment (stripping PADDED + PRIORITY).
pub(super) fn headers_fragment(payload: &[u8], flags: u8) -> Result<&[u8], u32> {
    let mut slice = strip_padding(payload, (flags & FLAG_PADDED) != 0)?;
    if (flags & FLAG_PRIORITY) != 0 {
        if slice.len() < 5 {
            return Err(ERR_FRAME_SIZE_ERROR);
        }
        slice = &slice[5..];
    }
    Ok(slice)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Setting {
    HeaderTableSize(u32),
    EnablePush(bool),
    MaxConcurrentStreams(u32),
    InitialWindowSize(u32),
    MaxFrameSize(u32),
    MaxHeaderListSize(u32),
    Unknown(u16, u32),
}

pub(super) fn parse_settings(payload: &[u8]) -> Result<Vec<Setting>, u32> {
    if !payload.len().is_multiple_of(6) {
        return Err(ERR_FRAME_SIZE_ERROR);
    }
    let mut out = Vec::with_capacity(payload.len() / 6);
    for chunk in payload.as_chunks::<6>().0 {
        let id = u16::from_be_bytes([chunk[0], chunk[1]]);
        let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
        let setting = match id {
            SETTINGS_HEADER_TABLE_SIZE => Setting::HeaderTableSize(val),
            SETTINGS_ENABLE_PUSH => match val {
                0 => Setting::EnablePush(false),
                1 => Setting::EnablePush(true),
                _ => return Err(ERR_PROTOCOL_ERROR),
            },
            SETTINGS_MAX_CONCURRENT_STREAMS => Setting::MaxConcurrentStreams(val),
            SETTINGS_INITIAL_WINDOW_SIZE => {
                if val > MAX_WINDOW_SIZE {
                    return Err(ERR_FLOW_CONTROL_ERROR);
                }
                Setting::InitialWindowSize(val)
            }
            SETTINGS_MAX_FRAME_SIZE => {
                if !(DEFAULT_MAX_FRAME_SIZE..=MAX_ALLOWED_FRAME_SIZE).contains(&val) {
                    return Err(ERR_PROTOCOL_ERROR);
                }
                Setting::MaxFrameSize(val)
            }
            SETTINGS_MAX_HEADER_LIST_SIZE => Setting::MaxHeaderListSize(val),
            other => Setting::Unknown(other, val),
        };
        out.push(setting);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_round_trip_masks_reserved_stream_bit() {
        let raw = [
            0x00,
            0x01,
            0x02,
            FRAME_HEADERS,
            FLAG_END_HEADERS,
            0x80,
            0x00,
            0x00,
            0x07,
        ];
        let hdr = FrameHeader::decode(raw);
        assert_eq!(hdr.length, 0x0102);
        assert_eq!(hdr.kind, FRAME_HEADERS);
        assert_eq!(hdr.flags, FLAG_END_HEADERS);
        assert_eq!(hdr.stream_id, 7);
        let enc = hdr.encode();
        assert_eq!(enc[5] & 0x80, 0);
        assert_eq!(FrameHeader::decode(enc), hdr);
    }

    #[test]
    fn settings_validation_enforces_rfc9113_bounds() {
        // Invalid ENABLE_PUSH = 2 -> PROTOCOL_ERROR
        assert_eq!(parse_settings(&[0, 2, 0, 0, 0, 2]), Err(ERR_PROTOCOL_ERROR));
        // Invalid INITIAL_WINDOW_SIZE = 0x8000_0000 -> FLOW_CONTROL_ERROR
        assert_eq!(
            parse_settings(&[0, 4, 0x80, 0, 0, 0]),
            Err(ERR_FLOW_CONTROL_ERROR)
        );
        // Invalid MAX_FRAME_SIZE = 16383 -> PROTOCOL_ERROR
        assert_eq!(
            parse_settings(&[0, 5, 0, 0, 0x3f, 0xff]),
            Err(ERR_PROTOCOL_ERROR)
        );
        // Non-multiple of 6 -> FRAME_SIZE_ERROR
        assert_eq!(parse_settings(&[0, 1, 0]), Err(ERR_FRAME_SIZE_ERROR));
        // Unknown setting ID is preserved/ignored.
        assert_eq!(
            parse_settings(&[0x00, 0xff, 0, 0, 0, 1]),
            Ok(vec![Setting::Unknown(0x00ff, 1)])
        );
    }
}
