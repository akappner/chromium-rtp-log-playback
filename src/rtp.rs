/// RFC 3550 RTP header parsing (12-byte fixed header + CSRCs + optional extension).
#[derive(Debug)]
pub struct RtpPacket {
    pub payload_type: u8,
    pub sequence: u16,
    #[allow(dead_code)]
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

pub fn parse_rtp(buf: &[u8]) -> Option<RtpPacket> {
    if buf.len() < 12 {
        return None;
    }
    let b0 = buf[0];
    if b0 >> 6 != 2 {
        return None; // version must be 2
    }
    let has_padding = (b0 >> 5) & 1 != 0;
    let has_extension = (b0 >> 4) & 1 != 0;
    let cc = (b0 & 0x0F) as usize;

    let pt = buf[1] & 0x7F;
    let seq = u16::from_be_bytes([buf[2], buf[3]]);
    let ts = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let ssrc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);

    let mut offset = 12 + cc * 4;
    if buf.len() < offset {
        return None;
    }
    if has_extension {
        if buf.len() < offset + 4 {
            return None;
        }
        let ext_words = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
        if buf.len() < offset {
            return None;
        }
    }

    let mut end = buf.len();
    if has_padding {
        if end <= offset {
            return None;
        }
        let pad = buf[end - 1] as usize;
        if pad == 0 || end - offset < pad {
            return None;
        }
        end -= pad;
    }

    Some(RtpPacket {
        payload_type: pt,
        sequence: seq,
        timestamp: ts,
        ssrc,
        payload: buf[offset..end].to_vec(),
    })
}

/// RFC 2198 — return the primary (last) block, if its payload type matches.
pub fn red_extract_primary(payload: &[u8], expected_pt: u8) -> Option<Vec<u8>> {
    let mut headers: Vec<(u8, Option<usize>)> = Vec::new();
    let mut i = 0;
    let mut saw_primary = false;
    while i < payload.len() {
        let b = payload[i];
        if b & 0x80 != 0 {
            // redundant block header (4 bytes)
            if i + 4 > payload.len() {
                return None;
            }
            let pt = b & 0x7F;
            let block_len = (((payload[i + 2] & 0x03) as usize) << 8) | (payload[i + 3] as usize);
            headers.push((pt, Some(block_len)));
            i += 4;
        } else {
            // primary header (1 byte) — fills the remainder
            let pt = b & 0x7F;
            headers.push((pt, None));
            i += 1;
            saw_primary = true;
            break;
        }
    }
    if !saw_primary {
        return None;
    }

    let mut data_pos = i;
    let last_idx = headers.len() - 1;
    for (j, (pt, blen)) in headers.iter().enumerate() {
        let block: &[u8] = match blen {
            None => &payload[data_pos..],
            Some(blen) => {
                if data_pos + blen > payload.len() {
                    return None;
                }
                let b = &payload[data_pos..data_pos + blen];
                data_pos += blen;
                b
            }
        };
        if j == last_idx {
            return if *pt == expected_pt {
                Some(block.to_vec())
            } else {
                None
            };
        }
    }
    None
}

/// Restore monotone sequence numbers across 16-bit wrap-around.
pub fn unwrap_seq(prev_unwrapped: i64, prev_seq16: u16, seq16: u16) -> i64 {
    let diff = seq16.wrapping_sub(prev_seq16);
    if diff < 0x8000 {
        prev_unwrapped + diff as i64
    } else {
        prev_unwrapped - (prev_seq16.wrapping_sub(seq16)) as i64
    }
}
