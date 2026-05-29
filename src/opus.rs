/// Inspect an Opus packet's TOC (RFC 6716 §3.1) and return
/// (samples_at_48kHz, channels).
pub fn opus_packet_info(payload: &[u8]) -> (u32, u8) {
    if payload.is_empty() {
        return (0, 1);
    }
    let toc = payload[0];
    let config = (toc >> 3) & 0x1F;
    let stereo = (toc >> 2) & 1;
    let c = toc & 0x03;

    // ms-per-frame * 10, to stay in integer math for the 2.5 ms CELT case.
    let ms_x10: u32 = if config < 12 {
        // SILK NB/MB/WB: 10, 20, 40, 60 ms
        [100, 200, 400, 600][(config & 3) as usize]
    } else if config < 16 {
        // Hybrid SWB/FB: 10, 20 ms
        [100, 200][(config & 1) as usize]
    } else {
        // CELT: 2.5, 5, 10, 20 ms
        [25, 50, 100, 200][(config & 3) as usize]
    };
    let samples_per_frame = ms_x10 * 48 / 10;

    let frames: u32 = match c {
        0 => 1,
        1 | 2 => 2,
        _ => {
            if payload.len() >= 2 {
                (payload[1] & 0x3F) as u32
            } else {
                1
            }
        }
    };

    (samples_per_frame * frames, if stereo != 0 { 2 } else { 1 })
}

/// A 1-byte TOC with a 0-byte body is a valid Opus packet; the decoder
/// renders it as PLC/comfort noise for the duration. Used to fill gaps when
/// mixing two streams onto a shared sample grid.
pub fn silence_packet(samples_at_48k: u32) -> Option<u8> {
    match samples_at_48k {
        120 => Some(0xE0),   // CELT FB 2.5 ms (config 28)
        240 => Some(0xE8),   // CELT FB 5 ms   (config 29)
        480 => Some(0xF0),   // CELT FB 10 ms  (config 30)
        960 => Some(0xF8),   // CELT FB 20 ms  (config 31)
        1920 => Some(0x10),  // SILK NB 40 ms  (config 2)
        2880 => Some(0x18),  // SILK NB 60 ms  (config 3)
        _ => None,
    }
}

fn opus_length(length: u32, out: &mut Vec<u8>) {
    if length < 252 {
        out.push(length as u8);
    } else {
        let rem = length - 252;
        out.push(252 + (rem & 3) as u8);
        out.push((rem >> 2) as u8);
    }
}

/// Convert a regular Opus packet to its self-delimited form (RFC 6716 App. B).
/// Required for every stream except the last when packing multi-stream Opus.
pub fn to_self_delimited(packet: &[u8]) -> Result<Vec<u8>, &'static str> {
    if packet.is_empty() {
        return Err("empty Opus packet");
    }
    let toc = packet[0];
    let c = toc & 0x03;
    let body = &packet[1..];
    let mut out = Vec::with_capacity(packet.len() + 2);
    out.push(toc);
    match c {
        0 => {
            opus_length(body.len() as u32, &mut out);
            out.extend_from_slice(body);
        }
        1 => {
            if body.len() % 2 != 0 {
                return Err("malformed code-1 Opus packet");
            }
            opus_length((body.len() / 2) as u32, &mut out);
            out.extend_from_slice(body);
        }
        2 => {
            if body.is_empty() {
                return Err("truncated code-2 Opus packet");
            }
            let (len1, hdr_n) = if body[0] < 252 {
                (body[0] as usize, 1)
            } else {
                if body.len() < 2 {
                    return Err("truncated code-2 length");
                }
                (body[0] as usize + 4 * body[1] as usize, 2)
            };
            if body.len() < hdr_n + len1 {
                return Err("truncated code-2 frame data");
            }
            let frame1 = &body[hdr_n..hdr_n + len1];
            let frame2 = &body[hdr_n + len1..];
            out.extend_from_slice(&body[..hdr_n]);
            opus_length(frame2.len() as u32, &mut out);
            out.extend_from_slice(frame1);
            out.extend_from_slice(frame2);
        }
        _ => return Err("code-3 Opus packets not supported in --merge"),
    }
    Ok(out)
}
