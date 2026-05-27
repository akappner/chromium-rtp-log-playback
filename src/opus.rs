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
